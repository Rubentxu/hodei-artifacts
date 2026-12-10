//! The galaxy proxy of HSP-367, at the HTTP level.
//!
//! It proves what the proxy promises against a Galaxy upstream that
//! behaves like the real one: the **collections** API v3 is spoken, the
//! artifact is delivered through a **signed redirection**, and the client
//! never sees the temporary URL that the upstream declares.
//!
//! The cases are the ones the acceptance criteria name:
//!
//! - the collection, its versions and one version are resolved against
//!   the upstream and served with the proxy's own links;
//! - the artifact is served after the signed redirection is followed
//!   **here**, and the second download is served by the proxy without
//!   asking the upstream again;
//! - a redirection to a host that the egress does not allow is refused,
//!   and so is a redirection to another origin when the repository does
//!   not allow it;
//! - the credential of the upstream does not travel to the host that the
//!   redirection leads to;
//! - bytes that are not the ones the upstream declared are withheld;
//! - the proxy does not publish.
//!
//! The real client (`ansible-galaxy`) against the same surface lives in
//! `hsp217_galaxy_client.rs`.

mod support;

use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sha2::Digest as _;
use support::{Answer, Curl, Deployment, FIRST_ACCOUNT};

#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

// ---------------------------------------------------------------------------
// The lab
// ---------------------------------------------------------------------------

/// The bodies a server served, with the path they were served for.
type ServedBodies = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// A server of the lab: it answers over the socket, counts what it was
/// asked and remembers the credential it was given.
struct Server {
    /// The port it listens on.
    port: u16,
    /// How many times each path was asked.
    asked: Arc<Mutex<HashMap<String, usize>>>,
    /// The `Authorization` header each path received.
    credentials: Arc<Mutex<HashMap<String, Option<String>>>>,
    /// The methods each path received.
    methods: Arc<Mutex<HashMap<String, Vec<String>>>>,
    /// The bodies the server served, with the path they were served for.
    ///
    /// They are what the upstream really said: a case that sweeps for a
    /// credential proves nothing if the upstream never sent one.
    served: ServedBodies,
}

impl Server {
    /// Starts a server that answers with the given handler.
    ///
    /// The handler receives the method and the target of the request and
    /// answers with the bytes of the response.
    fn start(handler: impl Fn(&str) -> Vec<u8> + Send + Sync + 'static) -> Server {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("the server binds");
        let port = listener.local_addr().expect("the address").port();
        let handler = Arc::new(handler);
        let asked: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
        let credentials: Arc<Mutex<HashMap<String, Option<String>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let methods: Arc<Mutex<HashMap<String, Vec<String>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let served: ServedBodies = Arc::new(Mutex::new(Vec::new()));
        let counted = Arc::clone(&asked);
        let seen = Arc::clone(&credentials);
        let verbs = Arc::clone(&methods);
        let bodies = Arc::clone(&served);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let counted = Arc::clone(&counted);
                let seen = Arc::clone(&seen);
                let verbs = Arc::clone(&verbs);
                let bodies = Arc::clone(&bodies);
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
                    let Some((line, rest)) = request.split_once("\r\n") else {
                        return;
                    };
                    let mut parts = line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let target = parts.next().unwrap_or_default().to_string();
                    let path = target.split('?').next().unwrap_or(&target).to_string();
                    // The header name arrives as the transport wrote it:
                    // the lookup is the one a reader makes, not one that
                    // depends on the case.
                    let credential = rest.lines().find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.trim()
                            .eq_ignore_ascii_case("authorization")
                            .then(|| value.trim().to_string())
                    });
                    *counted
                        .lock()
                        .expect("the counter")
                        .entry(path.clone())
                        .or_default() += 1;
                    seen.lock()
                        .expect("the credentials")
                        .insert(path.clone(), credential);
                    verbs
                        .lock()
                        .expect("the verbs")
                        .entry(path.clone())
                        .or_default()
                        .push(method.clone());
                    let answer = handler(&format!("{method} {target}"));
                    bodies
                        .lock()
                        .expect("the bodies")
                        .push((path.clone(), answer.clone()));
                    let _ = stream.write_all(&answer);
                    let _ = stream.flush();
                });
            }
        });
        Server {
            port,
            asked,
            credentials,
            methods,
            served,
        }
    }

    /// How many times the path was asked.
    fn asked_for(&self, path: &str) -> usize {
        self.asked
            .lock()
            .expect("the counter")
            .get(path)
            .copied()
            .unwrap_or(0)
    }

    /// The credential the path received, if it received one.
    fn credential_of(&self, path: &str) -> Option<String> {
        self.credentials
            .lock()
            .expect("the credentials")
            .get(path)
            .cloned()
            .flatten()
    }

    /// The methods the path received.
    fn methods_of(&self, path: &str) -> Vec<String> {
        self.methods
            .lock()
            .expect("the verbs")
            .get(path)
            .cloned()
            .unwrap_or_default()
    }

    /// The bodies the server served for a path.
    ///
    /// They are what the upstream really said.
    fn served_for(&self, path: &str) -> Vec<Vec<u8>> {
        self.served
            .lock()
            .expect("the bodies")
            .iter()
            .filter(|(served, _)| served == path)
            .map(|(_, body)| body.clone())
            .collect()
    }
}

/// The Galaxy upstream of the lab, the host where its signed redirection
/// lands and the host that the egress does not allow.
struct Lab {
    /// The Galaxy server: it speaks the collections API v3.
    galaxy: Server,
    /// The host where the signed redirection lands.
    storage: Server,
    /// A host that the egress does not allow.
    stranger: Server,
    /// The URL the artifact endpoint redirects to.
    signed: Arc<Mutex<String>>,
}

/// The digest of a byte string, as the protocol declares it.
fn the_digest(bytes: &[u8]) -> String {
    format!("{:x}", sha2::Sha256::digest(bytes))
}

/// A JSON answer of the lab.
fn json_answer(status: u16, document: &Value) -> Vec<u8> {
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

/// The answer of a path that the lab does not serve.
fn not_found() -> Vec<u8> {
    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
}

/// The answer of a redirection.
fn redirect(location: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

/// Starts the lab: a Galaxy upstream, the host where its signed
/// redirection lands and a host the egress does not allow.
fn start_lab(artifact: &[u8], digest: &str) -> Lab {
    start_lab_with_signed_metadata(artifact, digest, false)
}

fn start_lab_with_signed_metadata(artifact: &[u8], digest: &str, signed_metadata: bool) -> Lab {
    start_lab_with_metadata(
        artifact,
        digest,
        signed_metadata,
        json!({ "dependencies": {}, "tags": [] }),
        json!([{ "signature": "the signature of the collection" }]),
    )
}

/// Starts the lab with the metadata and the signatures that the upstream
/// declares in the document of the version.
///
/// They are a parameter because they are what the boundary of the promise
/// measures: the opaque subtrees of the upstream are kept as they are, and
/// what they say is not verified.
fn start_lab_with_metadata(
    artifact: &[u8],
    digest: &str,
    signed_metadata: bool,
    metadata: Value,
    signatures: Value,
) -> Lab {
    let served = artifact.to_vec();
    let digest = digest.to_string();
    let storage = Server::start(move |request| {
        let (_, target) = request.split_once(' ').unwrap_or(("", ""));
        let path = target.split('?').next().unwrap_or(target);
        match path {
            "/artifact/hodei-demo-1.0.0.tar.gz" => bytes_answer(200, &served),
            _ => not_found(),
        }
    });
    let stranger = Server::start(move |_request| bytes_answer(200, b"the bytes of a stranger"));

    let signed: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let location = Arc::clone(&signed);
    let base: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let the_base = Arc::clone(&base);
    let size = artifact.len();
    let galaxy = Server::start(move |request| {
        let (method, target) = request.split_once(' ').unwrap_or(("", ""));
        let path = target.split('?').next().unwrap_or(target);
        let base = the_base.lock().expect("the base").clone();
        match (method, path) {
            ("GET", "/api/") => json_answer(200, &json!({ "available_versions": { "v3": "v3/" } })),
            ("GET", "/api/v3/collections/hodei/demo/") => json_answer(
                200,
                &json!({
                    "href": format!("{base}/api/v3/collections/hodei/demo/"),
                    "namespace": { "name": "hodei" },
                    "name": "demo",
                    "created_at": "2024-01-01T00:00:00Z",
                    "updated_at": "2024-01-02T00:00:00Z",
                }),
            ),
            ("GET", "/api/v3/collections/hodei/demo/versions/") => json_answer(
                200,
                &json!({
                    "meta": { "count": 1 },
                    "links": { "next": Value::Null },
                    "data": [{
                        "href": format!("{base}/api/v3/collections/hodei/demo/versions/1.0.0/"),
                        "version": "1.0.0",
                        "created_at": "2024-01-02T00:00:00Z",
                    }],
                }),
            ),
            ("GET", "/api/v3/collections/hodei/demo/versions/1.0.0/") => json_answer(
                200,
                &json!({
                    "href": format!("{base}/api/v3/collections/hodei/demo/versions/1.0.0/"),
                    "namespace": { "name": "hodei" },
                    "collection": { "name": "demo" },
                    "version": "1.0.0",
                    "download_url": if signed_metadata {
                        location.lock().expect("the location").clone()
                    } else {
                        format!("{base}/api/v3/artifacts/collections/hodei/demo/1.0.0/")
                    },
                    "artifact": {
                        "filename": "hodei-demo-1.0.0.tar.gz",
                        "sha256": digest,
                        "size": size,
                    },
                    "metadata": metadata,
                    "signatures": signatures,
                }),
            ),
            // The artifact is delivered through a signed redirection, the
            // way the real upstream delivers it.
            ("GET", "/api/v3/artifacts/collections/hodei/demo/1.0.0/") => {
                let location = location.lock().expect("the location").clone();
                redirect(&location)
            }
            _ => not_found(),
        }
    });
    *base.lock().expect("the base") = format!("http://127.0.0.1:{}", galaxy.port);
    *signed.lock().expect("the signed") = format!(
        "http://127.0.0.1:{}/artifact/hodei-demo-1.0.0.tar.gz?signature=SIGNED-URL-SECRET&expires=1700000000",
        storage.port
    );
    Lab {
        galaxy,
        storage,
        stranger,
        signed,
    }
}

/// The proxy configuration of the lab.
fn the_proxy_config(port: u16, cross_origin: bool, credential: bool) -> Value {
    let mut upstream = json!({
        "id": "lab",
        "url": format!("http://127.0.0.1:{port}/"),
        "scopes": ["/"],
        "max_bytes": 1_048_576,
        "redirects": { "max": 3, "cross_origin": cross_origin },
    });
    if credential {
        upstream["credential_ref"] = json!("env:LAB_TOKEN");
    }
    json!({
        "upstream": upstream,
        "cache": { "ttl": { "metadata_secs": 300 }, "negative_secs": 0 },
    })
}

/// The hosts the egress is allowed to visit.
fn the_allowed_hosts(ports: &[u16]) -> String {
    ports
        .iter()
        .map(|port| format!("127.0.0.1:{port};private;http"))
        .collect::<Vec<_>>()
        .join(",")
}

static CALLS: AtomicUsize = AtomicUsize::new(0);

fn next(name: &str) -> PathBuf {
    let n = CALLS.fetch_add(1, Ordering::Relaxed);
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{n}"))
}

/// A GET to the galaxy surface, with the API key the dialect sends.
fn get(port: u16, path: &str, token: &str) -> Answer {
    let into = next("answer");
    let credential = format!("Token {token}");
    Curl::call_with_headers(
        port,
        "GET",
        path,
        "",
        None,
        &[("Authorization", credential.as_str())],
        Some(&into),
    )
    .run()
}

/// A POST to the galaxy surface, with the API key the dialect sends.
fn post(port: u16, path: &str, token: &str, body: &[u8]) -> Answer {
    let into = next("answer");
    let payload = next("payload");
    std::fs::write(&payload, body).expect("the payload");
    let credential = format!("Token {token}");
    Curl::call_with_headers(
        port,
        "POST",
        path,
        "",
        Some(&payload),
        &[("Authorization", credential.as_str())],
        Some(&into),
    )
    .run()
}

/// The document of an answer, as JSON.
fn the_document(answer: &Answer) -> Value {
    serde_json::from_slice(&answer.body).unwrap_or_else(|error| {
        panic!(
            "the answer is not a document: {error}: {}",
            String::from_utf8_lossy(&answer.body)
        )
    })
}

/// The path of the collection in the surface.
const COLLECTION: &str = "/galaxy/galaxy-proxy/api/v3/collections/hodei/demo";

// ---------------------------------------------------------------------------
// The cases
// ---------------------------------------------------------------------------

#[test]
fn the_proxy_resolves_the_collection_and_serves_the_artifact_it_declared() {
    let artifact = b"the bytes of the collection artifact, and nothing more".to_vec();
    let digest = the_digest(&artifact);
    let lab = start_lab(&artifact, &digest);

    let deployment = Deployment::new();
    deployment.seed_repositories(&[json!({
        "key": "galaxy-proxy",
        "format": "galaxy",
        "proxy": the_proxy_config(lab.galaxy.port, true, false),
    })]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let allowed = the_allowed_hosts(&[lab.galaxy.port, lab.storage.port]);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    // The discovery: the client finds the collections API v3 and no
    // other.
    let root = get(port, "/galaxy/galaxy-proxy/api/", &token);
    assert_eq!(root.status, 200);
    let root = the_document(&root);
    assert_eq!(root["available_versions"]["v3"], json!("v3/"));
    assert_eq!(
        root["available_versions"]
            .as_object()
            .expect("the versions")
            .len(),
        1,
        "the collections API v3 is the only one that is served: the legacy roles API is not"
    );

    // The collection: the identity and the history are the upstream's.
    let collection = get(port, COLLECTION, &token);
    assert_eq!(collection.status, 200);
    let collection = the_document(&collection);
    assert_eq!(collection["namespace"]["name"], json!("hodei"));
    assert_eq!(collection["name"], json!("demo"));
    assert_eq!(collection["updated_at"], json!("2024-01-02T00:00:00Z"));

    // The versions: the entries are the upstream's and the links are the
    // proxy's.
    let versions = get(port, &format!("{COLLECTION}/versions/?limit=100"), &token);
    assert_eq!(versions.status, 200);
    let versions = the_document(&versions);
    assert_eq!(versions["data"][0]["version"], json!("1.0.0"));
    assert_eq!(
        versions["data"][0]["href"],
        json!("/galaxy/galaxy-proxy/api/v3/collections/hodei/demo/versions/1.0.0/"),
        "the link of a version is the proxy's"
    );
    assert_eq!(versions["links"]["next"], Value::Null);

    // The version: the digest and the signatures are the upstream's and
    // the download URL is the proxy's.
    let version = get(port, &format!("{COLLECTION}/versions/1.0.0/"), &token);
    assert_eq!(version.status, 200);
    let version = the_document(&version);
    assert_eq!(version["artifact"]["sha256"], json!(digest));
    assert_eq!(
        version["signatures"][0]["signature"],
        json!("the signature of the collection"),
        "the signature of the collection is not degraded on the way"
    );
    let download = version["download_url"]
        .as_str()
        .expect("the download url")
        .to_string();
    assert!(
        download.starts_with("/galaxy/galaxy-proxy/artifact/"),
        "the download URL is the proxy's own: {download}"
    );

    // The artifact: the bytes are the upstream's, and they were
    // delivered through the signed redirection.
    let served = get(port, &download, &token);
    assert_eq!(served.status, 200);
    assert_eq!(served.body, artifact);
    assert_eq!(served.header("x-hodei-cache").as_deref(), Some("miss"));
    assert_eq!(
        lab.storage.asked_for("/artifact/hodei-demo-1.0.0.tar.gz"),
        1,
        "the redirection was followed"
    );

    // The second download: the proxy serves it and the upstream is not
    // asked again.
    let again = get(port, &download, &token);
    assert_eq!(again.status, 200);
    assert_eq!(again.body, artifact);
    assert_eq!(again.header("x-hodei-cache").as_deref(), Some("hit"));
    assert_eq!(
        lab.galaxy
            .asked_for("/api/v3/artifacts/collections/hodei/demo/1.0.0/"),
        1,
        "the upstream was asked once for the artifact"
    );
    assert_eq!(
        lab.storage.asked_for("/artifact/hodei-demo-1.0.0.tar.gz"),
        1,
        "the host of the redirection was asked once"
    );
    support::stop(&mut service);
}

#[test]
fn signed_metadata_never_persists_credentials() {
    use hodei_catalog::ProvenanceLedger as _;

    /// The credential the upstream signs its URL with.
    const SECRET: &[u8] = b"SIGNED-URL-SECRET";
    /// The path of the version document in the upstream.
    const VERSION: &str = "/api/v3/collections/hodei/demo/versions/1.0.0/";

    let artifact = b"artifact";
    let lab = start_lab_with_signed_metadata(artifact, &the_digest(artifact), true);
    let deployment = Deployment::new();
    deployment.seed_repositories(&[json!({
        "key": "galaxy-proxy",
        "format": "galaxy",
        "proxy": the_proxy_config(lab.galaxy.port, true, false),
    })]);
    let allowed = the_allowed_hosts(&[lab.galaxy.port, lab.storage.port]);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let answer = get(
        service.port,
        &format!("{COLLECTION}/versions/1.0.0/"),
        &token,
    );
    assert_eq!(answer.status, 200);
    assert!(!answer.body.windows(SECRET.len()).any(|part| part == SECRET));

    // The control of the case: the upstream really delivered a document
    // with the credential in it. Without this the case would pass in
    // vacuo, and it would prove nothing about the proxy.
    let delivered = lab.galaxy.served_for(VERSION);
    assert!(
        delivered
            .iter()
            .any(|body| body.windows(SECRET.len()).any(|part| part == SECRET)),
        "the upstream did not deliver a signed URL: the case would prove nothing"
    );

    // The artifact goes through the signed URL as well: the bytes are
    // fetched from the host it names, and its receipt is swept too.
    let download = the_document(&answer)["download_url"]
        .as_str()
        .expect("the download url")
        .to_string();
    let served = get(service.port, &download, &token);
    assert_eq!(served.status, 200);
    assert!(!served.body.windows(SECRET.len()).any(|part| part == SECRET));

    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let ledger = runtime.block_on(async {
        deployment
            .graph
            .as_ref()
            .expect("graph")
            .provenance_ledger()
            .await
    });
    // The ledger of the document: the receipt of the representation.
    let receipts = runtime.block_on(async {
        ledger
            .receipts_of(
                FIRST_ACCOUNT,
                "galaxy-proxy",
                "documents/galaxy/version/hodei/demo/1.0.0/",
            )
            .await
            .expect("receipts")
    });
    assert!(!receipts.is_empty());
    assert!(!format!("{receipts:?}").contains("SIGNED-URL-SECRET"));
    // The ledger of the artifact: the receipt of the bytes that came
    // through the signed URL.
    let artifact_receipts = runtime.block_on(async {
        ledger
            .receipts_of(
                FIRST_ACCOUNT,
                "galaxy-proxy",
                "artifacts/hodei/demo/1.0.0.tar.gz",
            )
            .await
            .expect("receipts")
    });
    assert!(
        !artifact_receipts.is_empty(),
        "the artifact was fetched and it has no receipt"
    );
    assert!(!format!("{artifact_receipts:?}").contains("SIGNED-URL-SECRET"));

    // The store: nothing of the credential is written in it.
    fn contains_secret(path: &Path) -> bool {
        if path.is_dir() {
            return std::fs::read_dir(path)
                .expect("CAS directory")
                .any(|entry| contains_secret(&entry.expect("CAS entry").path()));
        }
        std::fs::read(path)
            .expect("CAS file")
            .windows(b"SIGNED-URL-SECRET".len())
            .any(|part| part == b"SIGNED-URL-SECRET")
    }
    assert!(
        !contains_secret(Path::new(&deployment.cas)),
        "signed metadata credential persisted in CAS"
    );

    // The log of the service: the credential is not traced either.
    let log = deployment.the_log();
    assert!(
        !log.contains("SIGNED-URL-SECRET"),
        "the signed URL is in the log of the service"
    );

    // The errors of the route: they do not carry the credential.
    let refused = get(
        service.port,
        &format!(
            "/galaxy/galaxy-proxy/artifact/{}/hodei-demo-1.0.0.tar.gz",
            "0".repeat(64)
        ),
        &token,
    );
    assert_eq!(refused.status, 404);
    assert!(
        !refused
            .body
            .windows(SECRET.len())
            .any(|part| part == SECRET)
    );
    support::stop(&mut service);
}

#[test]
fn the_opaque_texts_of_the_upstream_are_kept_as_the_upstream_wrote_them() {
    /// A secret that the upstream hides in a tag, and not in the URL
    /// temporal.
    ///
    /// It is what the boundary of the promise is: the sanitization is of
    /// **fields**, not of values. A tag is a field of the allowlist, so
    /// its text is kept as it is, and the proxy does not certify what it
    /// says.
    const IN_A_TAG: &str = "SECRET-IN-THE-TAG";

    let artifact = b"the bytes of the collection artifact".to_vec();
    let digest = the_digest(&artifact);
    let lab = start_lab_with_metadata(
        &artifact,
        &digest,
        false,
        json!({
            "dependencies": { "acme.other": ">=1.0.0" },
            "tags": ["stable", IN_A_TAG],
        }),
        json!([{ "signature": "the signature of the collection" }]),
    );

    let deployment = Deployment::new();
    deployment.seed_repositories(&[json!({
        "key": "galaxy-proxy",
        "format": "galaxy",
        "proxy": the_proxy_config(lab.galaxy.port, true, false),
    })]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let allowed = the_allowed_hosts(&[lab.galaxy.port, lab.storage.port]);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);

    // What the client reads is the document of the version, and the
    // opaque texts of the upstream are there, **as they were written**.
    let answer = get(
        service.port,
        &format!("{COLLECTION}/versions/1.0.0/"),
        &token,
    );
    assert_eq!(answer.status, 200);
    let document = the_document(&answer);
    assert_eq!(
        document["metadata"]["tags"][1],
        json!(IN_A_TAG),
        "the text of a tag is kept as the upstream wrote it"
    );
    assert_eq!(
        document["metadata"]["dependencies"]["acme.other"],
        json!(">=1.0.0"),
        "the text of a dependency is kept as the upstream wrote it"
    );
    assert_eq!(
        document["signatures"][0]["signature"],
        json!("the signature of the collection"),
        "the text of a signature is kept as the upstream wrote it"
    );

    // And it is what is **persisted**: the store holds the text of the
    // tag, because the allowlist is of fields and not of values. The
    // proxy does not certify what that text says.
    fn contains(path: &Path, needle: &[u8]) -> bool {
        if path.is_dir() {
            return std::fs::read_dir(path)
                .expect("CAS directory")
                .any(|entry| contains(&entry.expect("CAS entry").path(), needle));
        }
        std::fs::read(path)
            .expect("CAS file")
            .windows(needle.len())
            .any(|part| part == needle)
    }
    assert!(
        contains(Path::new(&deployment.cas), IN_A_TAG.as_bytes()),
        "the opaque text of the upstream is what is kept: the allowlist is of fields"
    );

    support::stop(&mut service);
}

#[test]
fn the_client_never_sees_the_signed_url_of_the_upstream() {
    let artifact = b"the bytes of the collection artifact".to_vec();
    let digest = the_digest(&artifact);
    let lab = start_lab(&artifact, &digest);

    let deployment = Deployment::new();
    deployment.seed_repositories(&[json!({
        "key": "galaxy-proxy",
        "format": "galaxy",
        "proxy": the_proxy_config(lab.galaxy.port, true, false),
    })]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let allowed = the_allowed_hosts(&[lab.galaxy.port, lab.storage.port]);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    let version = get(port, &format!("{COLLECTION}/versions/1.0.0/"), &token);
    assert_eq!(version.status, 200);
    let text = String::from_utf8_lossy(&version.body).into_owned();
    assert!(
        !text.contains("SIGNED-URL-SECRET"),
        "the signed URL is not in the document the client reads: {text}"
    );
    assert!(
        !text.contains(&format!("127.0.0.1:{}", lab.storage.port)),
        "the host of the redirection is not in the document the client reads: {text}"
    );

    // The artifact itself: the answer carries the bytes and no
    // redirection to the upstream.
    let download = the_document(&version)["download_url"]
        .as_str()
        .expect("the download url")
        .to_string();
    let served = get(port, &download, &token);
    assert_eq!(served.status, 200);
    assert!(
        !served.headers.contains("SIGNED-URL-SECRET"),
        "the signed URL is not in the answer the client reads"
    );
    support::stop(&mut service);
}

#[test]
fn a_redirection_to_a_host_that_the_egress_does_not_allow_is_refused() {
    let artifact = b"the bytes of the collection artifact".to_vec();
    let digest = the_digest(&artifact);
    let lab = start_lab(&artifact, &digest);
    // The upstream redirects to a host the egress does not allow.
    *lab.signed.lock().expect("the signed") = format!(
        "http://127.0.0.1:{}/artifact/hodei-demo-1.0.0.tar.gz?signature=SIGNED-URL-SECRET",
        lab.stranger.port
    );

    let deployment = Deployment::new();
    deployment.seed_repositories(&[json!({
        "key": "galaxy-proxy",
        "format": "galaxy",
        "proxy": the_proxy_config(lab.galaxy.port, true, false),
    })]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let allowed = the_allowed_hosts(&[lab.galaxy.port, lab.storage.port]);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    let version = get(port, &format!("{COLLECTION}/versions/1.0.0/"), &token);
    assert_eq!(version.status, 200);
    let download = the_document(&version)["download_url"]
        .as_str()
        .expect("the download url")
        .to_string();
    let served = get(port, &download, &token);
    assert!(
        served.status == 502 || served.status == 504,
        "the artifact of a host that the egress does not allow is not served: {}",
        served.status
    );
    assert!(
        !String::from_utf8_lossy(&served.body).contains("the bytes of the collection artifact"),
        "nothing of the artifact is served: {}",
        String::from_utf8_lossy(&served.body)
    );
    assert_eq!(
        lab.stranger.asked_for("/artifact/hodei-demo-1.0.0.tar.gz"),
        0,
        "the host that the egress does not allow was never visited"
    );
    support::stop(&mut service);
}

#[test]
fn a_redirection_to_another_origin_is_refused_when_the_repository_does_not_allow_it() {
    let artifact = b"the bytes of the collection artifact".to_vec();
    let digest = the_digest(&artifact);
    let lab = start_lab(&artifact, &digest);

    let deployment = Deployment::new();
    deployment.seed_repositories(&[json!({
        "key": "galaxy-proxy",
        "format": "galaxy",
        "proxy": the_proxy_config(lab.galaxy.port, false, false),
    })]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let allowed = the_allowed_hosts(&[lab.galaxy.port, lab.storage.port]);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    let version = get(port, &format!("{COLLECTION}/versions/1.0.0/"), &token);
    assert_eq!(version.status, 200);
    let download = the_document(&version)["download_url"]
        .as_str()
        .expect("the download url")
        .to_string();
    let served = get(port, &download, &token);
    assert!(
        served.status == 502 || served.status == 504,
        "the redirection to another origin is refused: {}",
        served.status
    );
    assert_eq!(
        lab.storage.asked_for("/artifact/hodei-demo-1.0.0.tar.gz"),
        0,
        "the host of the redirection was never visited"
    );
    support::stop(&mut service);
}

#[test]
fn the_credential_of_the_upstream_does_not_travel_to_the_host_of_the_redirection() {
    let artifact = b"the bytes of the collection artifact".to_vec();
    let digest = the_digest(&artifact);
    let lab = start_lab(&artifact, &digest);

    let deployment = Deployment::new();
    deployment.seed_repositories(&[json!({
        "key": "galaxy-proxy",
        "format": "galaxy",
        "proxy": the_proxy_config(lab.galaxy.port, true, true),
    })]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let allowed = the_allowed_hosts(&[lab.galaxy.port, lab.storage.port]);
    let mut service = deployment.start(&[
        ("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str()),
        ("HODEI_PROXY__ALLOWED_CREDENTIALS", "LAB_TOKEN"),
        ("LAB_TOKEN", "the secret of the upstream"),
    ]);
    let port = service.port;

    let version = get(port, &format!("{COLLECTION}/versions/1.0.0/"), &token);
    assert_eq!(version.status, 200);
    let download = the_document(&version)["download_url"]
        .as_str()
        .expect("the download url")
        .to_string();
    let served = get(port, &download, &token);
    assert_eq!(served.status, 200);
    assert_eq!(served.body, artifact);

    // The credential travelled to the upstream and to nobody else.
    assert_eq!(
        lab.galaxy
            .credential_of("/api/v3/collections/hodei/demo/versions/1.0.0/"),
        Some("Bearer the secret of the upstream".to_string()),
        "the upstream receives the credential that is for it"
    );
    assert_eq!(
        lab.storage
            .credential_of("/artifact/hodei-demo-1.0.0.tar.gz"),
        None,
        "the host that the redirection leads to receives no credential"
    );
    support::stop(&mut service);
}

#[test]
fn the_bytes_that_are_not_the_ones_the_upstream_declared_are_withheld() {
    let artifact = b"the bytes of the collection artifact".to_vec();
    // The upstream declares a digest that is not the one of the bytes it
    // serves.
    let digest = the_digest(b"other bytes than the ones that are served");
    let lab = start_lab(&artifact, &digest);

    let deployment = Deployment::new();
    deployment.seed_repositories(&[json!({
        "key": "galaxy-proxy",
        "format": "galaxy",
        "proxy": the_proxy_config(lab.galaxy.port, true, false),
    })]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let allowed = the_allowed_hosts(&[lab.galaxy.port, lab.storage.port]);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    let version = get(port, &format!("{COLLECTION}/versions/1.0.0/"), &token);
    assert_eq!(version.status, 200);
    let download = the_document(&version)["download_url"]
        .as_str()
        .expect("the download url")
        .to_string();
    let served = get(port, &download, &token);
    assert!(
        served.status == 502 || served.status == 504,
        "the bytes that are not the ones declared are withheld: {}",
        served.status
    );
    assert!(
        !String::from_utf8_lossy(&served.body).contains("the bytes of the collection artifact"),
        "nothing of the artifact is served: {}",
        String::from_utf8_lossy(&served.body)
    );
    support::stop(&mut service);
}

#[test]
fn the_proxy_does_not_publish() {
    let artifact = b"the bytes of the collection artifact".to_vec();
    let digest = the_digest(&artifact);
    let lab = start_lab(&artifact, &digest);

    let deployment = Deployment::new();
    deployment.seed_repositories(&[json!({
        "key": "galaxy-proxy",
        "format": "galaxy",
        "proxy": the_proxy_config(lab.galaxy.port, true, false),
    })]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let allowed = the_allowed_hosts(&[lab.galaxy.port, lab.storage.port]);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    let published = post(
        port,
        "/galaxy/galaxy-proxy/api/v3/artifacts/collections/",
        &token,
        &artifact,
    );
    assert_eq!(
        published.status,
        405,
        "a proxy does not publish: {}",
        String::from_utf8_lossy(&published.body)
    );
    // The upstream never saw a write.
    assert!(
        lab.galaxy
            .methods_of("/api/v3/artifacts/collections/hodei/demo/1.0.0/")
            .iter()
            .all(|method| method == "GET"),
        "the upstream only received reads"
    );
    support::stop(&mut service);
}
