//! The cargo **group** of HSP-363 against the real client (`cargo`).
//!
//! A group cargo repository is an ordered list of members (hosted and
//! proxy) behind one sparse index. What the suites here demonstrate,
//! with the **real** `cargo` resolving through source replacement:
//!
//! # Precedence (the behavior the group documents)
//!
//! - The members are walked in the order the group's configuration
//!   declares, and that order **is the precedence**: the first member
//!   that offers a version owns it — its index line, its checksum and
//!   its bytes. A later member that offers the same version with the
//!   **same** checksum adds nothing: one line, one origin.
//! - A later member that offers the same version with a **different**
//!   checksum stops the resolution with an explicit **409**: the members
//!   disagree about the bytes of one version, and serving the first
//!   arbitrarily would hide a disagreement the operator has to resolve.
//!   Nothing is served.
//! - A crate name a **hosted** repository of the account already knows is
//!   **reserved**: the proxy members of the group contribute nothing for
//!   it (neither live nor from the cache), the hosted members still do,
//!   and a group with no hosted answer for it answers **409**. The
//!   reservation outranks the precedence of every proxy member.
//! - A member the principal **cannot read** (Cedar denies it) is omitted
//!   from the walk: no line of it is served, its name is not leaked, and
//!   the group never grants what the direct path would refuse.
//! - A member that cannot reach its upstream without a verified copy is
//!   a **miss**, not a failure: the next member is tried, and the offline
//!   error only comes out when **nobody** serves what was asked.
//! - The `config.json` of the group is **this service's**: the client
//!   reads the composed index and downloads every version here, whatever
//!   member backs it. The group never publishes.
//!
//! # What the client itself decides
//!
//! `cargo` reads the sparse index, downloads the `.crate` and verifies
//! the `cksum` its line declares: the suite never re-implements the
//! client. The `cargo` binary is required in the PATH: without it, the
//! suite **fails** saying it is missing. The credential travels in the
//! environment, never in argv.

mod support;

use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use sha2::{Digest as _, Sha256};
use support::{Answer, Curl, Deployment, FIRST_ACCOUNT};

/// The catalog seeder.
#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

/// Requires the `cargo` command line.
fn require_cargo() {
    let found = Command::new("cargo")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    assert!(
        found,
        "the cargo CLI is not installed: the Cargo suite needs `cargo` in the PATH"
    );
}

/// The sha256 in lowercase hex: the `cksum` of the index.
fn the_cksum(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The result of one run of the client.
struct Run {
    ok: bool,
    output: String,
}

/// An isolated `cargo`: its `CARGO_HOME`, its registry config and its
/// credential.
struct Client {
    root: PathBuf,
    cargo_home: PathBuf,
    token: String,
}

impl Client {
    /// A client whose `crates-io` source is **replaced** with a registry of
    /// the service: every resolution — index, download, cksum — is the
    /// client's own work against that one registry.
    fn consumer(root: &Path, name: &str, port: u16, repository: &str, token: &str) -> Self {
        let cargo_home = root.join(format!("cargo-home-{name}"));
        std::fs::create_dir_all(&cargo_home).expect("the cargo home");
        std::fs::write(
            cargo_home.join("config.toml"),
            format!(
                "[source.crates-io]\nreplace-with = \"hodei\"\n\n\
                 [registries.hodei]\nindex = \"sparse+http://127.0.0.1:{port}/cargo/{repository}/\"\n\n\
                 [registry]\nglobal-credential-providers = [\"cargo:token\"]\n"
            ),
        )
        .expect("the source replacement is written");
        Self::with_credentials(root, cargo_home, token)
    }

    /// A client that talks to **one registry by name** (no replacement):
    /// the way a producer publishes to the hosted member directly, the
    /// group never being a publish surface.
    fn publisher(root: &Path, name: &str, port: u16, repository: &str, token: &str) -> Self {
        let cargo_home = root.join(format!("cargo-home-{name}"));
        std::fs::create_dir_all(&cargo_home).expect("the cargo home");
        std::fs::write(
            cargo_home.join("config.toml"),
            format!(
                "[registries.hodei]\nindex = \"sparse+http://127.0.0.1:{port}/cargo/{repository}/\"\n\n\
                 [registry]\nglobal-credential-providers = [\"cargo:token\"]\n"
            ),
        )
        .expect("the registry config is written");
        Self::with_credentials(root, cargo_home, token)
    }

    fn with_credentials(root: &Path, cargo_home: PathBuf, token: &str) -> Self {
        std::fs::write(
            cargo_home.join("credentials.toml"),
            format!("[registry.hodei]\ntoken = \"{token}\"\n"),
        )
        .expect("the credentials are written");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(
                cargo_home.join("credentials.toml"),
                std::fs::Permissions::from_mode(0o600),
            )
            .expect("the credentials are private");
        }
        Self {
            root: root.to_path_buf(),
            cargo_home,
            token: token.to_string(),
        }
    }

    /// Runs the `cargo` with its home and its credential in the
    /// environment.
    fn run(&self, directory: &Path, args: &[&str]) -> Run {
        let output = Command::new("cargo")
            .args(args)
            .current_dir(directory)
            .env("CARGO_HOME", &self.cargo_home)
            .env("HOME", &self.root)
            .env("CARGO_REGISTRIES_HODEI_TOKEN", &self.token)
            .env("CARGO_NET_OFFLINE", "false")
            // The client writes into the target of the project it runs,
            // not into the one of the harness that executes it.
            .env("CARGO_TARGET_DIR", directory.join("target"))
            .output()
            .expect("cargo runs");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        Run {
            ok: output.status.success(),
            output: text,
        }
    }
}

/// The project of a crate, written to disk with the version it declares.
fn a_crate(root: &Path, name: &str, version: &str, body: &str) -> PathBuf {
    let directory = root.join(format!("{name}-{version}-src"));
    std::fs::create_dir_all(directory.join("src")).expect("the crate skeleton");
    std::fs::write(
        directory.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\ndescription = \"a crate served through the cargo group\"\nlicense = \"MIT\"\n"
        ),
    )
    .expect("the manifest is written");
    std::fs::write(directory.join("src/lib.rs"), body).expect("the library is written");
    directory
}

/// Packs a crate the way the registry packs it and returns the bytes of
/// the `.crate`: the checksum every index line about this version has to
/// declare.
fn the_packed_bytes(root: &Path, name: &str, version: &str) -> Vec<u8> {
    let directory = a_crate(
        root,
        name,
        version,
        "pub fn the_answer() -> i32 {\n    42\n}\n",
    );
    let packed = Command::new("cargo")
        .args(["package", "--allow-dirty", "--no-verify", "--offline"])
        .current_dir(&directory)
        .env("CARGO_HOME", root.join("cargo-home-packager"))
        .env("HOME", root)
        .env("CARGO_TARGET_DIR", directory.join("target"))
        .output()
        .expect("cargo package runs");
    assert!(
        packed.status.success(),
        "cargo package of {name} failed:\n{}{}",
        String::from_utf8_lossy(&packed.stdout),
        String::from_utf8_lossy(&packed.stderr)
    );
    let bytes = std::fs::read(directory.join(format!("target/package/{name}-{version}.crate")))
        .expect("the packaged crate");
    assert!(!bytes.is_empty(), "the packaged crate of {name} is empty");
    bytes
}

/// Publishes with the real client to a hosted member: the group is never
/// a publish surface, the member is.
fn publish_through_the_client(
    root: &Path,
    port: u16,
    repository: &str,
    token: &str,
    name: &str,
    version: &str,
    body: &str,
) {
    let producer = a_crate(root, name, version, body);
    let client = Client::publisher(root, "publish", port, repository, token);
    let published = client.run(
        &producer,
        &["publish", "--registry", "hodei", "--allow-dirty"],
    );
    assert!(
        published.ok,
        "cargo publish of {name} to {repository} failed:\n{}",
        published.output
    );
}

/// The consumer project of a suite: its dependencies are the arguments,
/// its main prints what the served crates answer.
fn a_consumer(root: &Path, name: &str, dependencies: &[(&str, &str)]) -> PathBuf {
    let directory = root.join(name);
    std::fs::create_dir_all(directory.join("src")).expect("the consumer skeleton");
    let mut manifest = String::from(
        "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n",
    );
    for (dependency, version) in dependencies {
        manifest.push_str(&format!("{dependency} = \"{version}\"\n"));
    }
    std::fs::write(directory.join("Cargo.toml"), manifest).expect("the manifest is written");
    let calls: Vec<String> = dependencies
        .iter()
        .map(|(dependency, _)| {
            let module = dependency.replace('-', "_");
            format!("    println!(\"{{}}\", {module}::the_answer());")
        })
        .collect();
    std::fs::write(
        directory.join("src/main.rs"),
        format!("fn main() {{\n{}\n}}\n", calls.join("\n")),
    )
    .expect("the main is written");
    directory
}

/// A port with nothing listening on it: the upstream of a member that is
/// down.
fn a_free_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("the port probe");
    let port = listener.local_addr().expect("the address").port();
    drop(listener);
    port
}

/// A minimal sparse upstream with a **memory of what it was asked**: the
/// log is how the suite proves which origin the bytes of a version came
/// from, and that a reserved name never leaked to it.
struct Upstream {
    port: u16,
    asked: Arc<Mutex<Vec<String>>>,
}

/// Starts an upstream: it binds first, tells its **real** port to the
/// builder — the port its `config.json` has to name — and serves what the
/// builder returned, recording every path it is asked for. A path without
/// a page answers 404. The `hostile` entries are **whole responses** the
/// upstream answers verbatim: a wire an honest server would never send,
/// for the suites that prove an integrity verdict stops the group.
fn start_upstream(
    build: impl FnOnce(u16) -> (HashMap<String, Vec<u8>>, Vec<(String, String)>),
) -> Upstream {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("the upstream binds");
    let port = listener.local_addr().expect("the address").port();
    let (pages, hostile_pages) = build(port);
    let hostile: HashMap<String, String> = hostile_pages.into_iter().collect();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let memory = Arc::clone(&asked);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let pages = pages.clone();
            let hostile = hostile.clone();
            let memory = Arc::clone(&memory);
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
                let Some(path) = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                else {
                    return;
                };
                memory.lock().expect("the log").push(path.to_string());
                let answer = match hostile.get(path) {
                    Some(wire) => wire.clone().into_bytes(),
                    None => match pages.get(path) {
                    Some(body) => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes()
                    .into_iter()
                    .chain(body.iter().copied())
                    .collect::<Vec<u8>>(),
                        None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec(),
                    },
                };
                let _ = stream.write_all(&answer);
                let _ = stream.flush();
            });
        }
    });
    Upstream { port, asked }
}

impl Upstream {
    /// The paths it was asked for, in order.
    fn asked_paths(&self) -> Vec<String> {
        self.asked.lock().expect("the log").clone()
    }

    /// Whether it was ever asked for a path that mentions `needle`.
    fn was_asked_about(&self, needle: &str) -> bool {
        self.asked_paths().iter().any(|path| path.contains(needle))
    }
}

/// The pages of a cargo upstream: the `config.json` that declares where
/// the `.crate` files live, already pointed at its own port.
fn a_cargo_upstream(pages: &mut HashMap<String, Vec<u8>>, port: u16) {
    pages.insert(
        "/config.json".to_string(),
        serde_json::json!({
            "dl": format!("http://127.0.0.1:{port}/files/{{crate}}/{{version}}.crate")
        })
        .to_string()
        .into_bytes(),
    );
}

/// The index line of one version, the way an upstream writes it.
fn an_index_line(name: &str, version: &str, cksum: &str, yanked: bool) -> String {
    serde_json::json!({
        "name": name,
        "vers": version,
        "deps": [],
        "cksum": cksum,
        "features": {},
        "yanked": yanked,
        "v": 2,
    })
    .to_string()
}

/// The sparse index document of a crate: one JSON per line.
fn an_index_document(lines: &[String]) -> Vec<u8> {
    lines.join("\n").into_bytes()
}

/// The index page and the file page of one version, as an upstream holds
/// them.
fn a_version_on(
    pages: &mut HashMap<String, Vec<u8>>,
    name: &str,
    version: &str,
    cksum: &str,
    yanked: bool,
    bytes: Vec<u8>,
) {
    let prefix = hodei_catalog::cargo::Route::index_path(name).expect("a valid name");
    pages.insert(
        format!("/{prefix}"),
        an_index_document(&[an_index_line(name, version, cksum, yanked)]),
    );
    pages.insert(format!("/files/{name}/{version}.crate"), bytes);
}

/// A `GET` on the cargo surface of the service: the body lands in a file
/// of the deployment, because an answer whose bytes are not captured says
/// a code and nothing else.
fn get(port: u16, root: &Path, path: &str, token: &str) -> Answer {
    let into = root.join("the-answer");
    let answer = Curl::call(port, "GET", path, token, None, None, Some(&into)).run();
    std::fs::remove_file(&into).ok();
    answer
}

/// The members of the group of a suite, in the order its configuration
/// declares.
fn the_group(deployment: &Deployment, key: &str, members: &[&str]) {
    deployment.seed_groups_raw(&[serde_json::json!({
        "key": key,
        "members": members,
        "format": "cargo",
    })]);
}

/// The proxy configuration a member carries: its upstream and its cache.
fn a_proxy(upstream_port: u16) -> serde_json::Value {
    serde_json::json!({
        "upstream": {
            "id": "lab",
            "url": format!("http://127.0.0.1:{upstream_port}/"),
            "scopes": ["/"],
            "max_bytes": 4_194_304,
        },
    })
}

/// Whether the principal may reach the upstreams of these ports.
fn allowed_hosts(ports: &[u16]) -> String {
    ports
        .iter()
        .map(|port| format!("127.0.0.1:{port};private;http"))
        .collect::<Vec<_>>()
        .join(",")
}

// ---------------------------------------------------------------------------
// AC#1: the real client resolves hosted and proxy content through the group
// ---------------------------------------------------------------------------

#[test]
fn cargo_fetches_and_builds_through_the_group_from_both_members() {
    require_cargo();
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    // The crate the HOSTED member owns: published with the real client.
    let own_bytes = the_packed_bytes(root, "hodei-group-own", "1.0.0");
    let own_cksum = the_cksum(&own_bytes);
    // The crate only the MIRROR member brings: served by a minimal sparse
    // upstream, with a second version the upstream declares **yanked**.
    // The yanked version is INSIDE the client's requirement (`1.0.0`
    // means `^1.0.0`, and `1.1.0` satisfies it): if the group did not
    // carry the yank of the origin, the client would pick it.
    let mirrored_bytes = the_packed_bytes(root, "hodei-group-mirror", "1.0.0");
    let mirrored_cksum = the_cksum(&mirrored_bytes);
    let yanked_bytes = the_packed_bytes(root, "hodei-group-mirror", "1.1.0");
    let yanked_cksum = the_cksum(&yanked_bytes);

    let upstream = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        let prefix = hodei_catalog::cargo::Route::index_path("hodei-group-mirror").expect("a name");
        pages.insert(
            format!("/{prefix}"),
            an_index_document(&[
                an_index_line("hodei-group-mirror", "1.0.0", &mirrored_cksum, false),
                an_index_line("hodei-group-mirror", "1.1.0", &yanked_cksum, true),
            ]),
        );
        pages.insert(
            "/files/hodei-group-mirror/1.0.0.crate".to_string(),
            mirrored_bytes.clone(),
        );
        pages.insert(
            "/files/hodei-group-mirror/1.1.0.crate".to_string(),
            yanked_bytes,
        );
        (pages, Vec::new())
    });

    deployment.seed_cargo(&[("cargo-hosted", serde_json::Value::Null)]);
    deployment.seed_cargo_proxies(&[("cargo-mirror", a_proxy(upstream.port))]);
    the_group(
        &deployment,
        "cargo-group",
        &["cargo-hosted", "cargo-mirror"],
    );

    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &allowed_hosts(&[upstream.port]),
    )]);
    let port = service.port;

    // The hosted member receives its crate through the real client: the
    // group is never a publish surface, the member is.
    publish_through_the_client(
        root,
        port,
        "cargo-hosted",
        &token,
        "hodei-group-own",
        "1.0.0",
        "pub fn the_answer() -> i32 {\n    42\n}\n",
    );

    // The config.json of the group is THIS service's: the client downloads
    // every version here, whatever member backs it.
    let config = get(port, root, "/cargo/cargo-group/config.json", &token);
    assert_eq!(config.status, 200, "the group config.json is not served");
    let config_body = String::from_utf8_lossy(&config.body).into_owned();
    assert!(
        config_body.contains(&format!("http://127.0.0.1:{port}/cargo/cargo-group")),
        "the dl of the group is not this service:\n{config_body}"
    );

    // The composed index of the hosted crate: the published line, with the
    // checksum of the bytes the client packed, and the member that owns it.
    let own_prefix = hodei_catalog::cargo::Route::index_path("hodei-group-own").expect("a name");
    let own_index = get(
        port,
        root,
        &format!("/cargo/cargo-group/{own_prefix}"),
        &token,
    );
    assert_eq!(own_index.status, 200, "{}", own_index.status);
    assert!(
        own_index
            .body
            .windows(own_cksum.len())
            .any(|window| window == own_cksum.as_bytes()),
        "the composed line does not carry the checksum of the published bytes"
    );
    assert_eq!(
        own_index.header("x-hodei-resolved-from").as_deref(),
        Some("cargo-hosted"),
        "the hosted member is the origin of its own crate"
    );

    // The composed index of the mirrored crate: the upstream's lines,
    // byte for byte — the yanked version keeps the yank its origin
    // declared.
    let mirror_prefix =
        hodei_catalog::cargo::Route::index_path("hodei-group-mirror").expect("a name");
    let mirror_index = get(
        port,
        root,
        &format!("/cargo/cargo-group/{mirror_prefix}"),
        &token,
    );
    assert_eq!(mirror_index.status, 200, "{}", mirror_index.status);
    let mirrored_body = String::from_utf8_lossy(&mirror_index.body).into_owned();
    assert!(
        mirrored_body.contains(&format!("\"cksum\":\"{mirrored_cksum}\"")),
        "the mirrored line does not carry the checksum its origin declared:\n{mirrored_body}"
    );
    assert!(
        mirrored_body.contains("\"vers\":\"1.1.0\"") && mirrored_body.contains("\"yanked\":true"),
        "the yanked version is not composed as its origin declared:\n{mirrored_body}"
    );
    assert_eq!(
        mirror_index.header("x-hodei-resolved-from").as_deref(),
        Some("cargo-mirror"),
        "the proxy member is the origin of the mirrored crate"
    );

    // The real client resolves BOTH dependencies through the group: it
    // reads the composed index, downloads each `.crate` and verifies the
    // cksum its own line declares.
    let client = Client::consumer(root, "consumer", port, "cargo-group", &token);
    let consumer = a_consumer(
        root,
        "consumer",
        &[
            ("hodei-group-own", "1.0.0"),
            ("hodei-group-mirror", "1.0.0"),
        ],
    );
    let fetched = client.run(&consumer, &["fetch"]);
    assert!(
        fetched.ok,
        "cargo fetch through the group failed:\n{}",
        fetched.output
    );

    // The download followed the winning line: the mirrored bytes were
    // asked of THEIR origin (the upstream of the mirror), and the bytes of
    // the hosted crate never leaked to any upstream.
    assert!(
        upstream.was_asked_about("/files/hodei-group-mirror/1.0.0.crate"),
        "the mirrored crate was not downloaded from its origin:\n{:?}",
        upstream.asked_paths()
    );
    assert!(
        !upstream.was_asked_about("hodei-group-own"),
        "the hosted crate leaked to the upstream:\n{:?}",
        upstream.asked_paths()
    );

    // And what compiles is what both members serve: the program prints the
    // answer of each dependency, and the yanked version was not picked.
    let built = client.run(&consumer, &["build"]);
    assert!(
        built.ok,
        "cargo build through the group failed:\n{}",
        built.output
    );
    let ran = client.run(&consumer, &["run", "--quiet"]);
    assert!(ran.ok, "cargo run failed:\n{}", ran.output);
    assert_eq!(
        ran.output
            .lines()
            .filter(|line| line.trim() == "42")
            .count(),
        2,
        "the built program is not the crates the members serve:\n{}",
        ran.output
    );
    let lock = std::fs::read_to_string(consumer.join("Cargo.lock")).expect("the lock");
    assert!(
        !lock.contains("version = \"1.1.0\""),
        "the client picked the yanked version the requirement allows:\n{lock}"
    );
    assert!(
        lock.contains("version = \"1.0.0\""),
        "the client did not resolve the version it needs:\n{lock}"
    );
    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// Precedence: the order of the configuration decides who owns a version
// ---------------------------------------------------------------------------

#[test]
fn the_member_order_of_the_config_is_the_precedence() {
    require_cargo();
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    // Two mirrors of the SAME bytes: one version, two members that agree.
    let bytes = the_packed_bytes(root, "hodei-mirrored-twice", "1.0.0");
    let cksum = the_cksum(&bytes);
    let mirrored = |port: u16| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        a_version_on(
            &mut pages,
            "hodei-mirrored-twice",
            "1.0.0",
            &cksum,
            false,
            bytes.clone(),
        );
        (pages, Vec::new())
    };
    let first = start_upstream(mirrored);
    let second = start_upstream(mirrored);

    deployment.seed_cargo_proxies(&[
        ("cargo-mirror-a", a_proxy(first.port)),
        ("cargo-mirror-b", a_proxy(second.port)),
    ]);
    the_group(
        &deployment,
        "cargo-group-ab",
        &["cargo-mirror-a", "cargo-mirror-b"],
    );
    the_group(
        &deployment,
        "cargo-group-ba",
        &["cargo-mirror-b", "cargo-mirror-a"],
    );

    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &allowed_hosts(&[first.port, second.port]),
    )]);
    let port = service.port;
    let prefix = hodei_catalog::cargo::Route::index_path("hodei-mirrored-twice").expect("a name");

    // The members agree about the bytes: one composed line, owned by the
    // FIRST member of each configuration.
    let ab = get(
        port,
        root,
        &format!("/cargo/cargo-group-ab/{prefix}"),
        &token,
    );
    assert_eq!(ab.status, 200, "{}", ab.status);
    assert_eq!(
        ab.header("x-hodei-resolved-from").as_deref(),
        Some("cargo-mirror-a"),
        "the first member of the configuration is not the owner"
    );
    let ba = get(
        port,
        root,
        &format!("/cargo/cargo-group-ba/{prefix}"),
        &token,
    );
    assert_eq!(ba.status, 200, "{}", ba.status);
    assert_eq!(
        ba.header("x-hodei-resolved-from").as_deref(),
        Some("cargo-mirror-b"),
        "the order of the configuration did not change the owner"
    );
    assert_eq!(ab.body, ba.body, "the composed line is not the same one");

    // And the download follows the winning line: the bytes come from the
    // origin the owner backs, never from the other member.
    let download = |group: &str| {
        get(
            port,
            root,
            &format!("/cargo/{group}/api/v1/crates/hodei-mirrored-twice/1.0.0/download"),
            &token,
        )
    };
    let from_a = download("cargo-group-ab");
    assert_eq!(from_a.status, 200, "{}", from_a.status);
    let from_b = download("cargo-group-ba");
    assert_eq!(from_b.status, 200, "{}", from_b.status);
    assert!(
        first.was_asked_about("/files/hodei-mirrored-twice/1.0.0.crate")
            && second.was_asked_about("/files/hodei-mirrored-twice/1.0.0.crate"),
        "each group did not download from the origin of its owner:\n{:?} {:?}",
        first.asked_paths(),
        second.asked_paths()
    );
    assert_eq!(
        from_a.body, bytes,
        "the served bytes are not the agreed ones"
    );
    assert_eq!(
        from_b.body, bytes,
        "the served bytes are not the agreed ones"
    );
    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// AC#2a: the same version with other bytes is an explicit conflict
// ---------------------------------------------------------------------------

#[test]
fn a_version_declared_with_other_bytes_by_two_members_is_a_conflict() {
    require_cargo();
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    // Two MIRROR members that declare the same version with different
    // checksums: the members disagree about the bytes of one version.
    // (A name a hosted member knows is reserved before this can happen:
    // the disagreement is between the members that can both contribute.)
    let honest_cksum = the_cksum(&[1u8; 32]);
    let forged_cksum = the_cksum(&[2u8; 32]);

    let honest = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        a_version_on(
            &mut pages,
            "hodei-group-clash",
            "1.0.0",
            &honest_cksum,
            false,
            vec![1u8; 32],
        );
        (pages, Vec::new())
    });
    let forged = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        a_version_on(
            &mut pages,
            "hodei-group-clash",
            "1.0.0",
            &forged_cksum,
            false,
            vec![2u8; 32],
        );
        (pages, Vec::new())
    });

    deployment.seed_cargo_proxies(&[
        ("cargo-mirror-a", a_proxy(honest.port)),
        ("cargo-mirror-b", a_proxy(forged.port)),
    ]);
    the_group(
        &deployment,
        "cargo-group",
        &["cargo-mirror-a", "cargo-mirror-b"],
    );

    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &allowed_hosts(&[honest.port, forged.port]),
    )]);
    let port = service.port;

    // Nothing is served: the conflict is a 409 that names the two members
    // and their two checksums, never a silent pick of the first.
    let prefix = hodei_catalog::cargo::Route::index_path("hodei-group-clash").expect("a name");
    let index = get(port, root, &format!("/cargo/cargo-group/{prefix}"), &token);
    assert_eq!(
        index.status, 409,
        "the disagreement was not refused: {}",
        index.status
    );
    let body = String::from_utf8_lossy(&index.body).into_owned();
    assert!(
        body.contains("cargo-mirror-a") && body.contains("cargo-mirror-b"),
        "the conflict does not name the two members:\n{body}"
    );
    assert!(
        body.contains(&honest_cksum[..12]) && body.contains(&forged_cksum[..12]),
        "the conflict does not show the two checksums:\n{body}"
    );

    // The download of the disputed version is refused the same way.
    let download = get(
        port,
        root,
        "/cargo/cargo-group/api/v1/crates/hodei-group-clash/1.0.0/download",
        &token,
    );
    assert_eq!(
        download.status, 409,
        "the disputed version was downloaded: {}",
        download.status
    );

    // And the real client does not build against bytes nobody can vouch
    // for together.
    let client = Client::consumer(root, "consumer", port, "cargo-group", &token);
    let consumer = a_consumer(root, "consumer", &[("hodei-group-clash", "1.0.0")]);
    let fetched = client.run(&consumer, &["fetch"]);
    assert!(
        !fetched.ok,
        "cargo fetched a version the members disagree about:\n{}",
        fetched.output
    );
    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// AC#2b: a name the hosted knows is reserved; the upstream is never asked
// ---------------------------------------------------------------------------

#[test]
fn a_name_the_hosted_knows_is_reserved_and_the_upstream_is_never_asked() {
    require_cargo();
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    // The mirror-first group: the reservation has to outrank the
    // precedence of the proxy member. The upstream tries to impersonate
    // BOTH reserved names.
    let upstream = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        a_version_on(
            &mut pages,
            "hodei-reserved",
            "9.9.9",
            &"9".repeat(64),
            false,
            vec![1u8; 8],
        );
        a_version_on(
            &mut pages,
            "hodei-keeper",
            "9.9.9",
            &"9".repeat(64),
            false,
            vec![1u8; 8],
        );
        (pages, Vec::new())
    });

    deployment.seed_cargo(&[
        ("cargo-hosted", serde_json::Value::Null),
        ("cargo-keeper", serde_json::Value::Null),
    ]);
    deployment.seed_cargo_proxies(&[("cargo-mirror", a_proxy(upstream.port))]);
    // The mirror is FIRST: precedence says proxy, reservation says hosted.
    the_group(
        &deployment,
        "cargo-group",
        &["cargo-mirror", "cargo-hosted"],
    );

    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &allowed_hosts(&[upstream.port]),
    )]);
    let port = service.port;

    // The hosted MEMBER published the reserved crate: its own lines are
    // what the group composes, never the upstream's forgery, whichever
    // member is first in the configuration.
    publish_through_the_client(
        root,
        port,
        "cargo-hosted",
        &token,
        "hodei-reserved",
        "1.0.0",
        "pub fn the_answer() -> i32 {\n    42\n}\n",
    );
    let reserved_prefix =
        hodei_catalog::cargo::Route::index_path("hodei-reserved").expect("a name");
    let served = get(
        port,
        root,
        &format!("/cargo/cargo-group/{reserved_prefix}"),
        &token,
    );
    assert_eq!(served.status, 200, "{}", served.status);
    let body = String::from_utf8_lossy(&served.body).into_owned();
    assert!(
        body.contains("\"vers\":\"1.0.0\"") && !body.contains("9.9.9"),
        "the group did not serve the hosted lines of the reserved crate:\n{body}"
    );
    assert_eq!(
        served.header("x-hodei-resolved-from").as_deref(),
        Some("cargo-hosted"),
        "the reservation did not keep the resolution inside the account"
    );

    // The keeper repository is NOT a member of the group, but it is a
    // hosted repository of the account: its name is reserved all the same,
    // and with no hosted answer in the group the answer is a 409 that says
    // who holds the name — not the upstream's lines, not a 404 that would
    // invite the client somewhere else.
    publish_through_the_client(
        root,
        port,
        "cargo-keeper",
        &token,
        "hodei-keeper",
        "1.0.0",
        "pub fn the_answer() -> i32 {\n    42\n}\n",
    );
    let keeper_prefix = hodei_catalog::cargo::Route::index_path("hodei-keeper").expect("a name");
    let refused = get(
        port,
        root,
        &format!("/cargo/cargo-group/{keeper_prefix}"),
        &token,
    );
    assert_eq!(
        refused.status, 409,
        "the reserved name was served: {}",
        refused.status
    );
    let refusal = String::from_utf8_lossy(&refused.body).into_owned();
    assert!(
        refusal.contains("cargo-keeper"),
        "the refusal does not say who holds the name:\n{refusal}"
    );
    assert!(
        !refusal.contains("9.9.9"),
        "the refusal leaked the upstream's content:\n{refusal}"
    );
    let download = get(
        port,
        root,
        "/cargo/cargo-group/api/v1/crates/hodei-keeper/1.0.0/download",
        &token,
    );
    assert_eq!(
        download.status, 409,
        "the reserved version was downloaded: {}",
        download.status
    );

    // And the upstream was NEVER asked about either name: a reservation is
    // not a question the group turns into a leak.
    assert!(
        !upstream.was_asked_about("hodei-reserved") && !upstream.was_asked_about("hodei-keeper"),
        "the reserved names leaked to the upstream:\n{:?}",
        upstream.asked_paths()
    );
    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// AC#2c: a failing member does not stop the group; the offline is honest
// ---------------------------------------------------------------------------

#[test]
fn a_failing_member_does_not_stop_the_group_and_the_offline_is_honest() {
    require_cargo();
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    // A proxy member whose upstream port is CLOSED: it cannot reach its
    // origin and holds no verified copy.
    let dead_port = a_free_port();

    // A live mirror, and the hosted member with its own crate.
    let own_bytes = the_packed_bytes(root, "hodei-group-own", "1.0.0");
    let own_cksum = the_cksum(&own_bytes);
    let upstream = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        let bytes = vec![3u8; 16];
        a_version_on(
            &mut pages,
            "hodei-mirror-only",
            "1.0.0",
            &the_cksum(&bytes),
            false,
            bytes,
        );
        (pages, Vec::new())
    });

    deployment.seed_cargo(&[("cargo-hosted", serde_json::Value::Null)]);
    deployment.seed_cargo_proxies(&[
        ("cargo-dead", a_proxy(dead_port)),
        ("cargo-mirror", a_proxy(upstream.port)),
    ]);
    the_group(
        &deployment,
        "cargo-group",
        &["cargo-dead", "cargo-hosted", "cargo-mirror"],
    );

    let token = support::token(FIRST_ACCOUNT, "alice");
    let allowed = allowed_hosts(&[dead_port, upstream.port]);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", &allowed)]);
    let port = service.port;
    publish_through_the_client(
        root,
        port,
        "cargo-hosted",
        &token,
        "hodei-group-own",
        "1.0.0",
        "pub fn the_answer() -> i32 {\n    42\n}\n",
    );

    let own_prefix = hodei_catalog::cargo::Route::index_path("hodei-group-own").expect("a name");
    // The dead member is FIRST in the configuration: the hosted crate is
    // served all the same, by the member that owns it.
    let own = get(
        port,
        root,
        &format!("/cargo/cargo-group/{own_prefix}"),
        &token,
    );
    assert_eq!(
        own.status, 200,
        "the dead member stopped the resolution of the hosted crate: {}",
        own.status
    );
    assert!(
        own.body
            .windows(own_cksum.len())
            .any(|window| window == own_cksum.as_bytes()),
        "the served line is not the hosted one"
    );

    // The crate only the live mirror has: the dead member is a miss and
    // the walk continues.
    let mirror_prefix =
        hodei_catalog::cargo::Route::index_path("hodei-mirror-only").expect("a name");
    let mirrored = get(
        port,
        root,
        &format!("/cargo/cargo-group/{mirror_prefix}"),
        &token,
    );
    assert_eq!(
        mirrored.status, 200,
        "the live mirror after the dead member was not tried: {}",
        mirrored.status
    );

    // A crate NOBODY has: the honest answer is the offline of the failing
    // member, not a 404 that would mean "this group does not know it".
    let nowhere_prefix = hodei_catalog::cargo::Route::index_path("hodei-nowhere").expect("a name");
    let nowhere = get(
        port,
        root,
        &format!("/cargo/cargo-group/{nowhere_prefix}"),
        &token,
    );
    assert_eq!(
        nowhere.status, 503,
        "a group with a down member answered {} for a crate nobody has",
        nowhere.status
    );

    // With the proxy plane offline, the members serve what they HOLD:
    // the hosted crate keeps being served, and the mirrored index — a
    // document the proxy member already verified in the first round —
    // keeps being served from its cache. A crate nobody holds is still
    // an honest offline, never an invented answer.
    support::stop(&mut service);
    let mut again = deployment.start_on(
        port,
        &[
            ("HODEI_PROXY__ALLOWED_HOSTS", &allowed),
            ("HODEI_PROXY__OFFLINE", "true"),
        ],
    );
    let still = get(
        port,
        root,
        &format!("/cargo/cargo-group/{own_prefix}"),
        &token,
    );
    assert_eq!(
        still.status, 200,
        "the hosted crate stopped being served: {}",
        still.status
    );
    let held = get(
        port,
        root,
        &format!("/cargo/cargo-group/{mirror_prefix}"),
        &token,
    );
    assert_eq!(
        held.status, 200,
        "the verified copy of the mirror stopped being served offline: {}",
        held.status
    );
    assert_eq!(
        held.header("x-hodei-resolved-from").as_deref(),
        Some("cargo-mirror"),
        "the offline copy did not come from the member that holds it"
    );
    let dark = get(
        port,
        root,
        &format!("/cargo/cargo-group/{nowhere_prefix}"),
        &token,
    );
    assert_eq!(
        dark.status, 503,
        "offline, a crate nobody holds answered {} instead of the honest offline",
        dark.status
    );
    support::stop(&mut again);
}

// ---------------------------------------------------------------------------
// AC#2: the offline reinstall — a clean client cache served by the
// proxy member's cache
// ---------------------------------------------------------------------------

#[test]
fn the_proxy_cache_of_a_member_serves_the_offline_reinstall() {
    require_cargo();
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    let upstream = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        // The bytes are REAL crates: the client verifies the checksum of
        // the line and then unpacks what it downloaded.
        let cached = the_packed_bytes(root, "hodei-group-mirror", "1.0.0");
        a_version_on(
            &mut pages,
            "hodei-group-mirror",
            "1.0.0",
            &the_cksum(&cached),
            false,
            cached,
        );
        let fresh = the_packed_bytes(root, "hodei-mirror-fresh", "1.0.0");
        a_version_on(
            &mut pages,
            "hodei-mirror-fresh",
            "1.0.0",
            &the_cksum(&fresh),
            false,
            fresh,
        );
        (pages, Vec::new())
    });

    deployment.seed_cargo(&[("cargo-hosted", serde_json::Value::Null)]);
    deployment.seed_cargo_proxies(&[("cargo-mirror", a_proxy(upstream.port))]);
    the_group(
        &deployment,
        "cargo-group",
        &["cargo-hosted", "cargo-mirror"],
    );

    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &allowed_hosts(&[upstream.port]),
    )]);
    let port = service.port;

    // First round with network: the client fetches through the group and
    // the proxy member keeps a verified copy of the version.
    let warm = Client::consumer(root, "warm", port, "cargo-group", &token);
    let warm_project = a_consumer(root, "warm", &[("hodei-group-mirror", "1.0.0")]);
    let fetched = warm.run(&warm_project, &["fetch"]);
    assert!(fetched.ok, "the first fetch failed:\n{}", fetched.output);
    let online_requests = upstream.asked_paths().len();

    // The upstream goes dark for the proxy plane: no member can reach it.
    support::stop(&mut service);
    let mut service = deployment.start_on(
        port,
        &[
            (
                "HODEI_PROXY__ALLOWED_HOSTS",
                &allowed_hosts(&[upstream.port]),
            ),
            ("HODEI_PROXY__OFFLINE", "true"),
        ],
    );

    // A CLEAN client (a fresh CARGO_HOME: no index cache, no downloads)
    // reinstalls the version the proxy member verified before: the group
    // answers from the member's cache, and the upstream is not contacted —
    // the request count does not move.
    let clean = Client::consumer(root, "clean", port, "cargo-group", &token);
    let clean_project = a_consumer(root, "clean", &[("hodei-group-mirror", "1.0.0")]);
    let offline = clean.run(&clean_project, &["fetch"]);
    assert!(
        offline.ok,
        "the reinstall did not work from the member's cache:\n{}",
        offline.output
    );
    assert_eq!(
        upstream.asked_paths().len(),
        online_requests,
        "the offline reinstall leaked to the upstream:\n{:?}",
        upstream.asked_paths()
    );

    // A version the proxy member NEVER verified is not served: the group
    // does not invent content while offline.
    let never = Client::consumer(root, "never", port, "cargo-group", &token);
    let never_project = a_consumer(root, "never", &[("hodei-mirror-fresh", "1.0.0")]);
    let refused = never.run(&never_project, &["fetch"]);
    assert!(
        !refused.ok,
        "a version nobody verified was served offline:\n{}",
        refused.output
    );
    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// AC#2d: a member the principal cannot read is omitted, without leaking
// ---------------------------------------------------------------------------

#[test]
fn a_member_the_principal_cannot_read_is_omitted_from_the_group() {
    require_cargo();
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    let upstream = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        let bytes = vec![6u8; 16];
        a_version_on(
            &mut pages,
            "hodei-mirror-only",
            "1.0.0",
            &the_cksum(&bytes),
            false,
            bytes,
        );
        (pages, Vec::new())
    });

    deployment.seed_cargo(&[("cargo-hosted", serde_json::Value::Null)]);
    deployment.seed_cargo_proxies(&[("cargo-mirror", a_proxy(upstream.port))]);
    the_group(
        &deployment,
        "cargo-group",
        &["cargo-hosted", "cargo-mirror"],
    );

    // alice reads the group and the hosted member, but NOT the proxy
    // member: Cedar decides on the group AND each member.
    let mut policy = String::new();
    policy.push_str(&format!(
        "permit(principal == Iam::User::\"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice\", action == Artifacts::Action::\"UploadAsset\", resource);\n"
    ));
    for key in ["cargo-group", "cargo-hosted"] {
        policy.push_str(&format!(
            "permit(principal == Iam::User::\"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice\", action == Artifacts::Action::\"DownloadAsset\", resource == Artifacts::Repository::\"hrn:hodei:artifacts:eu:{FIRST_ACCOUNT}:repository/{key}\");\n"
        ));
    }
    deployment.write_policy(&policy);

    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &allowed_hosts(&[upstream.port]),
    )]);
    let port = service.port;
    publish_through_the_client(
        root,
        port,
        "cargo-hosted",
        &token,
        "hodei-group-own",
        "1.0.0",
        "pub fn the_answer() -> i32 {\n    42\n}\n",
    );

    // The crate of the member she CAN read: the group composes it.
    let own_prefix = hodei_catalog::cargo::Route::index_path("hodei-group-own").expect("a name");
    let own = get(
        port,
        root,
        &format!("/cargo/cargo-group/{own_prefix}"),
        &token,
    );
    assert_eq!(
        own.status, 200,
        "the readable member was not used: {}",
        own.status
    );
    assert_eq!(
        own.header("x-hodei-resolved-from").as_deref(),
        Some("cargo-hosted"),
    );

    // The crate ONLY the unreadable member has: it is not served, and the
    // refusal neither names the member nor carries any of its content.
    let mirror_prefix =
        hodei_catalog::cargo::Route::index_path("hodei-mirror-only").expect("a name");
    let hidden = get(
        port,
        root,
        &format!("/cargo/cargo-group/{mirror_prefix}"),
        &token,
    );
    assert_eq!(
        hidden.status, 404,
        "the unreadable member contributed: {}",
        hidden.status
    );
    let body = String::from_utf8_lossy(&hidden.body).into_owned();
    assert!(
        !body.contains("cargo-mirror") && !body.contains("hodei-mirror-only"),
        "the refusal leaks the hidden member:\n{body}"
    );
    let download = get(
        port,
        root,
        "/cargo/cargo-group/api/v1/crates/hodei-mirror-only/1.0.0/download",
        &token,
    );
    assert_eq!(
        download.status, 404,
        "the version of the unreadable member was downloaded: {}",
        download.status
    );

    // And reading the group never opens the member's direct path.
    let direct = get(
        port,
        root,
        &format!("/cargo/cargo-mirror/{mirror_prefix}"),
        &token,
    );
    assert_eq!(
        direct.status, 403,
        "the direct path of the hidden member answers {}: Cedar's denial is a 403",
        direct.status
    );
    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// AC#2: an integrity or security verdict STOPS the group — typed, never
// guessed from a message, never walked past
// ---------------------------------------------------------------------------

#[test]
fn an_upstream_with_an_unusable_response_stops_the_group_and_is_not_walked_past() {
    require_cargo();
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    // The BAD mirror's upstream declares a checksum that is not a sha256:
    // an integrity verdict about its transport — the same failure class
    // as a body that carries more bytes than it announced, which the
    // guard refuses on its own (the unit proof lives next to the guard).
    // The good mirror holds the same crate: if the group walked the
    // verdict past as a miss, the client would resolve from another
    // member whose origin just failed a rule — and never know.
    let bytes = the_packed_bytes(root, "hodei-group-excess", "1.0.0");
    let cksum = the_cksum(&bytes);
    let bad = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        let prefix = hodei_catalog::cargo::Route::index_path("hodei-group-excess").expect("a name");
        let document =
            an_index_document(&[an_index_line("hodei-group-excess", "1.0.0", &cksum, false)]);
        // The hostile answer carries the body too: a document whose
        // declared checksum is not a sha256.
        let hostile = vec![(
            format!("/{prefix}"),
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                 x-checksum-sha256: not-a-sha256\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{}",
                document.len(),
                String::from_utf8_lossy(&document)
            ),
        )];
        (pages, hostile)
    });
    let good = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        a_version_on(
            &mut pages,
            "hodei-group-excess",
            "1.0.0",
            &cksum,
            false,
            bytes,
        );
        (pages, Vec::new())
    });

    deployment.seed_cargo_proxies(&[
        ("cargo-mirror-bad", a_proxy(bad.port)),
        ("cargo-mirror-ok", a_proxy(good.port)),
    ]);
    the_group(
        &deployment,
        "cargo-group",
        &["cargo-mirror-bad", "cargo-mirror-ok"],
    );

    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &allowed_hosts(&[bad.port, good.port]),
    )]);
    let port = service.port;
    let prefix = hodei_catalog::cargo::Route::index_path("hodei-group-excess").expect("a name");

    let index = get(port, root, &format!("/cargo/cargo-group/{prefix}"), &token);
    assert_eq!(
        index.status, 502,
        "the integrity verdict did not stop the walk: {}",
        index.status
    );
    let body = String::from_utf8_lossy(&index.body).into_owned();
    assert!(
        body.contains("is not a sha256"),
        "the refusal does not say the declared checksum is unusable:\n{body}"
    );
    // And the walk never continued: the good mirror was not asked for
    // the crate the bad one failed a rule about.
    assert!(
        good.asked_paths().is_empty(),
        "the group resolved from the other member past an integrity verdict:\n{:?}",
        good.asked_paths()
    );
    support::stop(&mut service);
}

#[test]
fn an_upstream_the_egress_policy_forbids_stops_the_group_and_is_not_walked_past() {
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    // The VEILED mirror's upstream is deliberately outside the egress
    // policy: a security verdict about the route, not an outage. The
    // open mirror holds the crate.
    let veiled_port = a_free_port();
    let bytes = vec![8u8; 32];
    let cksum = the_cksum(&bytes);
    let open = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        a_version_on(
            &mut pages,
            "hodei-group-veiled",
            "1.0.0",
            &cksum,
            false,
            bytes,
        );
        (pages, Vec::new())
    });

    deployment.seed_cargo_proxies(&[
        ("cargo-mirror-veiled", a_proxy(veiled_port)),
        ("cargo-mirror-open", a_proxy(open.port)),
    ]);
    the_group(
        &deployment,
        "cargo-group",
        &["cargo-mirror-veiled", "cargo-mirror-open"],
    );

    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        // The VEILED port is NOT here: the egress policy forbids it.
        &allowed_hosts(&[open.port]),
    )]);
    let port = service.port;
    let prefix = hodei_catalog::cargo::Route::index_path("hodei-group-veiled").expect("a name");

    let index = get(port, root, &format!("/cargo/cargo-group/{prefix}"), &token);
    assert_eq!(
        index.status, 502,
        "the egress verdict did not stop the walk: {}",
        index.status
    );
    let body = String::from_utf8_lossy(&index.body).into_owned();
    assert!(
        body.contains("the egress policy does not allow that upstream"),
        "the refusal does not say the route is forbidden:\n{body}"
    );
    assert!(
        open.asked_paths().is_empty(),
        "the group resolved from the other member past an egress verdict:\n{:?}",
        open.asked_paths()
    );
    support::stop(&mut service);
}

#[test]
fn a_member_with_a_corrupted_cache_stops_the_group_and_is_not_walked_past() {
    require_cargo();
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    // Two mirrors of the same version; the documents differ in one
    // trailing byte so each member holds its OWN blob. Mirror A's cached
    // blob is corrupted the way bit rot would: offline, the integrity
    // check of its cache fails, and that is a verdict about the member,
    // not an outage — the walk stops instead of silently serving from B.
    let bytes = the_packed_bytes(root, "hodei-group-shadow", "1.0.0");
    let cksum = the_cksum(&bytes);
    let shadow = |port: u16, trailing: &[u8]| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        let prefix = hodei_catalog::cargo::Route::index_path("hodei-group-shadow").expect("a name");
        let mut document =
            an_index_document(&[an_index_line("hodei-group-shadow", "1.0.0", &cksum, false)]);
        document.extend_from_slice(trailing);
        pages.insert(format!("/{prefix}"), document.clone());
        pages.insert(
            "/files/hodei-group-shadow/1.0.0.crate".to_string(),
            bytes.clone(),
        );
        (pages, Vec::new())
    };
    let first = start_upstream(|port| shadow(port, b""));
    let second = start_upstream(|port| shadow(port, b"\n"));

    deployment.seed_cargo_proxies(&[
        ("cargo-mirror-a", a_proxy(first.port)),
        ("cargo-mirror-b", a_proxy(second.port)),
    ]);
    the_group(
        &deployment,
        "cargo-group",
        &["cargo-mirror-a", "cargo-mirror-b"],
    );

    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &allowed_hosts(&[first.port, second.port]),
    )]);
    let port = service.port;
    let prefix = hodei_catalog::cargo::Route::index_path("hodei-group-shadow").expect("a name");

    // One composed read: both members are walked and both keep a
    // verified copy of their document.
    let warm = get(port, root, &format!("/cargo/cargo-group/{prefix}"), &token);
    assert_eq!(warm.status, 200, "{}", warm.status);

    // The upstream of mirror A goes dark for the proxy plane, and its
    // cached blob rots: the bytes on disk are no longer its digest.
    support::stop(&mut service);
    let document = {
        let mut document =
            an_index_document(&[an_index_line("hodei-group-shadow", "1.0.0", &cksum, false)]);
        document.extend_from_slice(b"");
        document
    };
    the_blob_is_corrupted(&deployment, &document);
    let mut again = deployment.start_on(
        port,
        &[
            (
                "HODEI_PROXY__ALLOWED_HOSTS",
                &allowed_hosts(&[first.port, second.port]),
            ),
            ("HODEI_PROXY__OFFLINE", "true"),
        ],
    );

    let index = get(port, root, &format!("/cargo/cargo-group/{prefix}"), &token);
    assert_eq!(
        index.status, 502,
        "the corrupted cache of a member was walked past: {}",
        index.status
    );
    let body = String::from_utf8_lossy(&index.body).into_owned();
    assert!(
        body.contains("integrity check") || body.contains("expected digest"),
        "the refusal does not say the cache rotted:\n{body}"
    );
    support::stop(&mut again);
}

/// Breaks the blob that holds exactly these bytes, the way bit rot
/// would: the bytes on disk stop being their digest.
fn the_blob_is_corrupted(deployment: &Deployment, content: &[u8]) {
    fn blobs(directory: &Path, found: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                blobs(&path, found);
            } else {
                found.push(path);
            }
        }
    }
    let mut every = Vec::new();
    blobs(Path::new(&deployment.cas), &mut every);
    let holder = every
        .into_iter()
        .find(|path| std::fs::read(path).is_ok_and(|bytes| bytes == content))
        .expect("the cached blob is in the content store");
    let mut bytes = std::fs::read(&holder).expect("the blob reads");
    for byte in bytes.iter_mut().take(16) {
        *byte = byte.wrapping_add(0xA5);
    }
    std::fs::write(&holder, bytes).expect("the blob is corrupted");
}

// ---------------------------------------------------------------------------
// AC#2: a member that disagrees with ITSELF is a conflict for the
// download too — the first line is never a silent pick
// ---------------------------------------------------------------------------

#[test]
fn a_member_that_disagrees_with_itself_is_a_conflict_for_the_download_too() {
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    // One mirror whose upstream index declares the SAME version twice
    // with different checksums: the member disagrees with itself, and
    // both the composed index and the download refuse it.
    let honest = the_cksum(&[1u8; 32]);
    let other = the_cksum(&[2u8; 32]);
    let upstream = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        let prefix = hodei_catalog::cargo::Route::index_path("hodei-group-twin").expect("a name");
        pages.insert(
            format!("/{prefix}"),
            an_index_document(&[
                an_index_line("hodei-group-twin", "1.0.0", &honest, false),
                an_index_line("hodei-group-twin", "1.0.0", &other, false),
            ]),
        );
        (pages, Vec::new())
    });

    deployment.seed_cargo_proxies(&[("cargo-mirror-dup", a_proxy(upstream.port))]);
    the_group(&deployment, "cargo-group", &["cargo-mirror-dup"]);

    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &allowed_hosts(&[upstream.port]),
    )]);
    let port = service.port;
    let prefix = hodei_catalog::cargo::Route::index_path("hodei-group-twin").expect("a name");

    let index = get(port, root, &format!("/cargo/cargo-group/{prefix}"), &token);
    assert_eq!(
        index.status, 409,
        "the self-disagreement was not refused on the index: {}",
        index.status
    );
    let body = String::from_utf8_lossy(&index.body).into_owned();
    assert!(
        body.contains("cargo-mirror-dup")
            && body.contains(&honest[..12])
            && body.contains(&other[..12]),
        "the conflict does not name the member and its two checksums:\n{body}"
    );

    // The download hits the same rejection — both through the group and on
    // the direct proxy path: taking the first line would be a silent pick of
    // bytes nobody agreed on.
    let download = get(
        port,
        root,
        "/cargo/cargo-group/api/v1/crates/hodei-group-twin/1.0.0/download",
        &token,
    );
    assert_eq!(
        download.status, 409,
        "the download picked the first line of a self-disagreeing member: {}",
        download.status
    );
    let direct_download = get(
        port,
        root,
        "/cargo/cargo-mirror-dup/api/v1/crates/hodei-group-twin/1.0.0/download",
        &token,
    );
    assert_eq!(
        direct_download.status, 409,
        "the direct proxy download picked the first line of a self-disagreeing index: {}",
        direct_download.status
    );
    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// AC#2: a reservation whose holder the caller cannot read is never named
// ---------------------------------------------------------------------------

#[test]
fn a_reservation_the_caller_cannot_read_is_never_named() {
    require_cargo();
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    // The mirror-first group of the account; the upstream impersonates
    // the name the hosted member will hold.
    let upstream = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        a_version_on(
            &mut pages,
            "hodei-private",
            "9.9.9",
            &"9".repeat(64),
            false,
            vec![1u8; 8],
        );
        (pages, Vec::new())
    });

    deployment.seed_cargo(&[("cargo-hosted", serde_json::Value::Null)]);
    deployment.seed_cargo_proxies(&[("cargo-mirror", a_proxy(upstream.port))]);
    the_group(
        &deployment,
        "cargo-group",
        &["cargo-mirror", "cargo-hosted"],
    );

    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &allowed_hosts(&[upstream.port]),
    )]);
    let port = service.port;
    publish_through_the_client(
        root,
        port,
        "cargo-hosted",
        &token,
        "hodei-private",
        "1.0.0",
        "pub fn the_answer() -> i32 {\n    42\n}\n",
    );

    // From now on alice cannot READ the hosted member: it still holds
    // the name — the reservation is a fact of the account — but its
    // existence is not hers to learn.
    let mut policy = String::new();
    policy.push_str(&format!(
        "permit(principal == Iam::User::\"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice\", action == Artifacts::Action::\"UploadAsset\", resource);\n"
    ));
    for key in ["cargo-group", "cargo-mirror"] {
        policy.push_str(&format!(
            "permit(principal == Iam::User::\"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice\", action == Artifacts::Action::\"DownloadAsset\", resource == Artifacts::Repository::\"hrn:hodei:artifacts:eu:{FIRST_ACCOUNT}:repository/{key}\");\n"
        ));
    }
    deployment.write_policy(&policy);
    support::stop(&mut service);
    let mut service = deployment.start_on(
        port,
        &[(
            "HODEI_PROXY__ALLOWED_HOSTS",
            &allowed_hosts(&[upstream.port]),
        )],
    );

    let prefix = hodei_catalog::cargo::Route::index_path("hodei-private").expect("a name");
    let absent_prefix = hodei_catalog::cargo::Route::index_path("hodei-nowhere").expect("a name");
    let genuine_miss = get(
        port,
        root,
        &format!("/cargo/cargo-mirror/{absent_prefix}"),
        &token,
    );
    the_canonical_miss(&genuine_miss, "a genuine upstream miss on the direct path");

    let index = get(port, root, &format!("/cargo/cargo-group/{prefix}"), &token);
    the_canonical_miss(&index, "the hidden reservation on the group index");
    assert_eq!(
        index.body, genuine_miss.body,
        "the hidden reservation body differs from a genuine miss"
    );
    let download = get(
        port,
        root,
        "/cargo/cargo-group/api/v1/crates/hodei-private/1.0.0/download",
        &token,
    );
    the_canonical_miss(&download, "the hidden reservation on the group download");
    assert_eq!(download.body, genuine_miss.body);

    // The direct proxy path is bound by the same rule: the name is
    // blocked — the impersonation is not served — and the refusal is
    // byte-for-byte identical to a genuine upstream miss.
    let direct = get(port, root, &format!("/cargo/cargo-mirror/{prefix}"), &token);
    the_canonical_miss(&direct, "the hidden reservation on the direct proxy path");
    assert_eq!(
        direct.body, genuine_miss.body,
        "the direct proxy 404 body is an oracle against a genuine miss"
    );

    // And the impersonation was never consulted, whoever asks.
    assert!(
        !upstream.was_asked_about("hodei-private"),
        "the hidden reservation leaked the name to the upstream:\n{:?}",
        upstream.asked_paths()
    );
    support::stop(&mut service);
}

#[test]
fn a_readable_holder_after_an_unreadable_one_is_still_named() {
    require_cargo();
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    let upstream = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        a_version_on(
            &mut pages,
            "hodei-dual-held",
            "9.9.9",
            &"9".repeat(64),
            false,
            vec![1u8; 8],
        );
        (pages, Vec::new())
    });

    deployment.seed_cargo(&[
        ("cargo-hosted-a", serde_json::Value::Null),
        ("cargo-hosted-b", serde_json::Value::Null),
    ]);
    deployment.seed_cargo_proxies(&[("cargo-mirror", a_proxy(upstream.port))]);

    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &allowed_hosts(&[upstream.port]),
    )]);
    let port = service.port;
    for hosted in ["cargo-hosted-a", "cargo-hosted-b"] {
        publish_through_the_client(
            root,
            port,
            hosted,
            &token,
            "hodei-dual-held",
            "1.0.0",
            "pub fn the_answer() -> i32 {\n    42\n}\n",
        );
    }
    let prefix = hodei_catalog::cargo::Route::index_path("hodei-dual-held").expect("a name");

    // Test BOTH visibility directions so that regardless of catalog scan
    // order, one direction visits the unreadable holder FIRST: the scan must
    // continue and name the readable holder instead of returning early.
    for (readable, hidden) in [
        ("cargo-hosted-b", "cargo-hosted-a"),
        ("cargo-hosted-a", "cargo-hosted-b"),
    ] {
        let mut policy = String::new();
        for key in ["cargo-mirror", readable] {
            policy.push_str(&format!(
                "permit(principal == Iam::User::\"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice\", action == Artifacts::Action::\"DownloadAsset\", resource == Artifacts::Repository::\"hrn:hodei:artifacts:eu:{FIRST_ACCOUNT}:repository/{key}\");\n"
            ));
        }
        deployment.write_policy(&policy);
        support::stop(&mut service);
        service = deployment.start_on(
            port,
            &[(
                "HODEI_PROXY__ALLOWED_HOSTS",
                &allowed_hosts(&[upstream.port]),
            )],
        );

        let answer = get(port, root, &format!("/cargo/cargo-mirror/{prefix}"), &token);
        assert_eq!(
            answer.status, 409,
            "with {hidden} hidden and {readable} readable, the scan stopped early: {}",
            answer.status
        );
        let body = String::from_utf8_lossy(&answer.body).into_owned();
        assert!(
            body.contains(readable) && !body.contains(hidden),
            "expected {readable} named and {hidden} omitted:\n{body}"
        );
    }
    assert!(
        !upstream.was_asked_about("hodei-dual-held"),
        "the upstream was asked despite the hosted holders"
    );
    support::stop(&mut service);
}

#[test]
fn an_upstream_that_rejects_the_credential_stops_the_group() {
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    let bytes = vec![5u8; 32];
    let cksum = the_cksum(&bytes);
    let prefix = hodei_catalog::cargo::Route::index_path("hodei-group-auth").expect("a name");
    let rejecting = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        let hostile = vec![(
            format!("/{prefix}"),
            "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer realm=\"private\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
        )];
        (pages, hostile)
    });
    let fallback = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        a_version_on(
            &mut pages,
            "hodei-group-auth",
            "1.0.0",
            &cksum,
            false,
            bytes,
        );
        (pages, Vec::new())
    });

    deployment.seed_cargo_proxies(&[
        ("cargo-mirror-auth", a_proxy(rejecting.port)),
        ("cargo-mirror-fallback", a_proxy(fallback.port)),
    ]);
    the_group(
        &deployment,
        "cargo-group",
        &["cargo-mirror-auth", "cargo-mirror-fallback"],
    );

    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &allowed_hosts(&[rejecting.port, fallback.port]),
    )]);
    let port = service.port;

    let index = get(port, root, &format!("/cargo/cargo-group/{prefix}"), &token);
    assert_eq!(
        index.status, 502,
        "a rejected upstream credential did not stop the group: {}",
        index.status
    );
    let body = String::from_utf8_lossy(&index.body).into_owned();
    assert!(
        body.contains("credential"),
        "the refusal does not report the credential rejection:\n{body}"
    );
    assert!(
        fallback.asked_paths().is_empty(),
        "the group walked past a rejected credential to the next member:\n{:?}",
        fallback.asked_paths()
    );
    support::stop(&mut service);
}

#[test]
fn an_upstream_that_answers_403_stops_the_group_and_is_not_walked_past() {
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    let bytes = vec![6u8; 32];
    let cksum = the_cksum(&bytes);
    let prefix = hodei_catalog::cargo::Route::index_path("hodei-group-forbid").expect("a name");
    let forbidding = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        let hostile = vec![(
            format!("/{prefix}"),
            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
        )];
        (pages, hostile)
    });
    let fallback = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        a_version_on(
            &mut pages,
            "hodei-group-forbid",
            "1.0.0",
            &cksum,
            false,
            bytes,
        );
        (pages, Vec::new())
    });

    deployment.seed_cargo_proxies(&[
        ("cargo-mirror-forbid", a_proxy(forbidding.port)),
        ("cargo-mirror-fallback", a_proxy(fallback.port)),
    ]);
    the_group(
        &deployment,
        "cargo-group",
        &["cargo-mirror-forbid", "cargo-mirror-fallback"],
    );

    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &allowed_hosts(&[forbidding.port, fallback.port]),
    )]);
    let port = service.port;

    let index = get(port, root, &format!("/cargo/cargo-group/{prefix}"), &token);
    assert_eq!(
        index.status, 502,
        "a 403 authorization refusal from upstream did not stop the group: {}",
        index.status
    );
    assert!(
        fallback.asked_paths().is_empty(),
        "the group walked past a 403 refusal to the second member:\n{:?}",
        fallback.asked_paths()
    );
    support::stop(&mut service);
}
// ---------------------------------------------------------------------------
// The trust channel speaks of CRATES, in both member kinds, and never
// changes the walk's shape: a hidden line is a miss, not an abort, and
// every hidden or unserved case answers the ONE canonical no-answer.
// ---------------------------------------------------------------------------

/// The one canonical no-answer: every hidden or unserved case answers
/// byte for byte this verdict, so existence cannot be read from the
/// shape of a refusal.
fn the_canonical_miss(answer: &Answer, what: &str) {
    assert_eq!(answer.status, 404, "{what} answered {}", answer.status);
    assert_eq!(
        String::from_utf8_lossy(&answer.body),
        "{\"error\":\"not found\"}",
        "{what} did not answer the canonical body"
    );
}

/// Stores a `.crate` blob in the deployment CAS and registers its catalog
/// asset record on a proxy repository, matching an operator cache-warm
/// prior to calling `POST /api/v1/promotions`.
fn stage_cached_crate(
    deployment: &Deployment,
    repository: &str,
    name: &str,
    version: &str,
    bytes: &[u8],
) {
    use hodei_catalog::{CatalogWriter as _, PackageCoordinates, Publication};
    use hodei_hub::{BlobStore as _, FileBlobStore};

    let tenant = deployment
        .graph
        .as_ref()
        .expect("graph profile tenant is present");
    let blobs = FileBlobStore::new(&deployment.cas).expect("the blob store opens");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime");
    rt.block_on(async {
        let digest = blobs.put(bytes).await.expect("the crate blob is stored");
        let store = tenant.catalog_store().await;
        store
            .publish(
                FIRST_ACCOUNT,
                Publication {
                    repository: repository.to_string(),
                    asset_path: format!("{name}/-/{name}-{version}.crate"),
                    coordinates: PackageCoordinates {
                        package_name: name.to_string(),
                        package_version: version.to_string(),
                    },
                    digest,
                    size_bytes: bytes.len() as u64,
                    tags: Vec::new(),
                    actor: "operator".to_string(),
                    correlation_id: "stage-cached-crate".to_string(),
                    overwrite: false,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .expect("the cached crate is registered in the catalog");
    });
}

/// Promotes one digest of one repository through the real promotions API.
fn the_promotion(
    deployment: &Deployment,
    port: u16,
    token: &str,
    repository: &str,
    path: &str,
    digest: &str,
) {
    let body = serde_json::json!({
        "repository": repository,
        "path": path,
        "digest": format!("sha256:{digest}"),
    })
    .to_string();
    let file = deployment.directory.path().join("promotion.json");
    std::fs::write(&file, body).expect("the promotion body is written");
    let answer = Curl::call(
        port,
        "POST",
        "/api/v1/promotions",
        token,
        Some(&file),
        Some("application/json"),
        None,
    )
    .run();
    assert!(
        (200..300).contains(&answer.status),
        "the promotion of {digest} on {repository} failed: {} {}",
        answer.status,
        String::from_utf8_lossy(&answer.body)
    );
}

#[test]
fn the_trusted_channel_speaks_of_crates_in_the_group() {
    require_cargo();
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    // The trusted mirror's upstream: two versions of one crate and a
    // second crate an OPEN proxy also mirrors.
    let mirrored_one = the_packed_bytes(root, "hodei-trusted-mirrored", "1.0.0");
    let mirrored_one_cksum = the_cksum(&mirrored_one);
    let mirrored_two = the_packed_bytes(root, "hodei-trusted-mirrored", "2.0.0");
    let mirrored_two_cksum = the_cksum(&mirrored_two);
    let shared = the_packed_bytes(root, "hodei-shared-trusted", "1.0.0");
    let shared_cksum = the_cksum(&shared);
    let mirrored_prefix =
        hodei_catalog::cargo::Route::index_path("hodei-trusted-mirrored").expect("a name");
    // The digest of the index DOCUMENT the mirror caches: promoting it
    // alone must expose nothing, because the client consumes crates.
    let mirrored_document = an_index_document(&[
        an_index_line(
            "hodei-trusted-mirrored",
            "1.0.0",
            &mirrored_one_cksum,
            false,
        ),
        an_index_line(
            "hodei-trusted-mirrored",
            "2.0.0",
            &mirrored_two_cksum,
            false,
        ),
    ]);
    let mirrored_document_cksum = the_cksum(&mirrored_document);

    let trusted_upstream = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        pages.insert(format!("/{mirrored_prefix}"), mirrored_document.clone());
        pages.insert(
            "/files/hodei-trusted-mirrored/1.0.0.crate".to_string(),
            mirrored_one.clone(),
        );
        pages.insert(
            "/files/hodei-trusted-mirrored/2.0.0.crate".to_string(),
            mirrored_two.clone(),
        );
        a_version_on(
            &mut pages,
            "hodei-shared-trusted",
            "1.0.0",
            &shared_cksum,
            false,
            shared.clone(),
        );
        (pages, Vec::new())
    });
    let open_upstream = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        a_version_on(
            &mut pages,
            "hodei-shared-trusted",
            "1.0.0",
            &shared_cksum,
            false,
            shared.clone(),
        );
        // Decoy for M-B: the trusted hosted repo owns hodei-trusted-own.
        // Even while unadmitted (hidden), it reserves the name so this
        // upstream is never consulted.
        a_version_on(
            &mut pages,
            "hodei-trusted-own",
            "9.9.9",
            &"9".repeat(64),
            false,
            vec![7u8; 16],
        );
        (pages, Vec::new())
    });

    // Two trusted members and two open ones, behind one group.
    deployment.seed_repositories(&[
        serde_json::json!({
            "key": "cargo-trusted-hosted",
            "format": "cargo",
            "trusted": true,
        }),
        serde_json::json!({
            "key": "cargo-trusted-mirror",
            "format": "cargo",
            "proxy": a_proxy(trusted_upstream.port),
            "trusted": true,
        }),
        serde_json::json!({
            "key": "cargo-open-proxy",
            "format": "cargo",
            "proxy": a_proxy(open_upstream.port),
        }),
        serde_json::json!({
            "key": "cargo-open-hosted",
            "format": "cargo",
        }),
    ]);
    the_group(
        &deployment,
        "cargo-group-all",
        &[
            "cargo-trusted-hosted",
            "cargo-trusted-mirror",
            "cargo-open-proxy",
            "cargo-open-hosted",
        ],
    );
    // Stage the cached .crate blobs on the trusted mirror so `POST /api/v1/promotions`
    // can promote them once verified; before promotion, the trusted channel hides
    // them on index and download alike (canonical 404).
    stage_cached_crate(
        &deployment,
        "cargo-trusted-mirror",
        "hodei-trusted-mirrored",
        "1.0.0",
        &mirrored_one,
    );
    stage_cached_crate(
        &deployment,
        "cargo-trusted-mirror",
        "hodei-trusted-mirrored",
        "2.0.0",
        &mirrored_two,
    );
    stage_cached_crate(
        &deployment,
        "cargo-trusted-mirror",
        "hodei-shared-trusted",
        "1.0.0",
        &shared,
    );

    let token = support::token(FIRST_ACCOUNT, "alice");
    // A policy that promotes everything: what is tested is the CHANNEL,
    // not the admission rules.
    let policy = hodei_trust_policy::TrustPolicy::new("default", "1", Vec::new());
    let policy_path = root.join("trust-policy.json");
    std::fs::write(
        &policy_path,
        serde_json::to_vec(&policy).expect("the trust policy serializes"),
    )
    .expect("the trust policy is written");
    let mut service = deployment.start(&[
        (
            "HODEI_TRUST__POLICY_FILE",
            policy_path.to_string_lossy().as_ref(),
        ),
        (
            "HODEI_PROXY__ALLOWED_HOSTS",
            &allowed_hosts(&[trusted_upstream.port, open_upstream.port]),
        ),
    ]);
    let port = service.port;

    // The trusted HOSTED member receives its crate through the real
    // client; the open hosted one is the sanity channel.
    publish_through_the_client(
        root,
        port,
        "cargo-trusted-hosted",
        &token,
        "hodei-trusted-own",
        "1.0.0",
        "pub fn the_answer() -> i32 {\n    42\n}\n",
    );
    publish_through_the_client(
        root,
        port,
        "cargo-open-hosted",
        &token,
        "hodei-open-own",
        "1.0.0",
        "pub fn the_answer() -> i32 {\n    42\n}\n",
    );
    let own_cksum = the_cksum(&the_packed_bytes(root, "hodei-trusted-own", "1.0.0"));
    let own_prefix = hodei_catalog::cargo::Route::index_path("hodei-trusted-own").expect("a name");
    let open_prefix = hodei_catalog::cargo::Route::index_path("hodei-open-own").expect("a name");

    // Warm the trusted mirror: the direct reads CACHE the documents and
    // the crates while the channel hides them — hidden, not absent.
    let direct_index = get(
        port,
        root,
        &format!("/cargo/cargo-trusted-mirror/{mirrored_prefix}"),
        &token,
    );
    the_canonical_miss(
        &direct_index,
        "the unpromoted mirror index on the direct path",
    );
    let direct_one = get(
        port,
        root,
        "/cargo/cargo-trusted-mirror/api/v1/crates/hodei-trusted-mirrored/1.0.0/download",
        &token,
    );
    the_canonical_miss(&direct_one, "the unpromoted crate on the direct path");
    let direct_two = get(
        port,
        root,
        "/cargo/cargo-trusted-mirror/api/v1/crates/hodei-trusted-mirrored/2.0.0/download",
        &token,
    );
    the_canonical_miss(
        &direct_two,
        "the second unpromoted crate on the direct path",
    );

    // BEFORE any promotion: nothing the channel hides exists for the
    // group OR the direct paths, and the answer is THE canonical one —
    // byte for byte identical, so existence cannot be read from the shape
    // of a refusal.
    let direct_hosted_own = get(
        port,
        root,
        &format!("/cargo/cargo-trusted-hosted/{own_prefix}"),
        &token,
    );
    the_canonical_miss(
        &direct_hosted_own,
        "the unpromoted hosted crate on its direct index path",
    );
    let own = get(
        port,
        root,
        &format!("/cargo/cargo-group-all/{own_prefix}"),
        &token,
    );
    the_canonical_miss(&own, "the unpromoted hosted crate through the group");
    // M-B: the unpromoted trusted hosted crate STILL reserves the name
    // against proxies (anti-impersonation), yet its holder is invisible:
    // canonical 404, no holder name, and open_upstream is never consulted.
    let reserved_open_proxy = get(
        port,
        root,
        &format!("/cargo/cargo-open-proxy/{own_prefix}"),
        &token,
    );
    the_canonical_miss(
        &reserved_open_proxy,
        "the unpromoted trusted holder on a direct proxy path",
    );
    assert!(
        !open_upstream.was_asked_about("hodei-trusted-own"),
        "the unpromoted trusted hosted crate failed to reserve the name:\n{:?}",
        open_upstream.asked_paths()
    );
    let mirrored = get(
        port,
        root,
        &format!("/cargo/cargo-group-all/{mirrored_prefix}"),
        &token,
    );
    the_canonical_miss(&mirrored, "the unpromoted mirrored crate through the group");
    assert_eq!(
        mirrored.body, direct_index.body,
        "the group and the direct path answer different no-things"
    );

    // The open channel is untouched: its lines serve without promotion.
    let open = get(
        port,
        root,
        &format!("/cargo/cargo-group-all/{open_prefix}"),
        &token,
    );
    assert_eq!(open.status, 200, "the open channel lost its lines");

    // The shared crate: BOTH members hold it, the trusted one FIRST in
    // precedence. Its lines are unpromoted: the trusted member offers
    // nothing — and that is a MISS, not an abort: the walk continues and
    // the open proxy serves. The answer says who served it.
    let shared_prefix =
        hodei_catalog::cargo::Route::index_path("hodei-shared-trusted").expect("a name");
    let shared = get(
        port,
        root,
        &format!("/cargo/cargo-group-all/{shared_prefix}"),
        &token,
    );
    assert_eq!(
        shared.status, 200,
        "the hidden lines of the trusted member aborted the walk: {}",
        shared.status
    );
    assert_eq!(
        shared.header("x-hodei-resolved-from").as_deref(),
        Some("cargo-open-proxy"),
        "the walk did not continue past the hidden lines of the trusted member"
    );

    // (c) A grant on the index DOCUMENT exposes nothing: the client
    // consumes crates, and admission judges checksums.
    the_promotion(
        &deployment,
        port,
        &token,
        "cargo-trusted-mirror",
        &mirrored_prefix,
        &mirrored_document_cksum,
    );
    let doc_granted = get(
        port,
        root,
        &format!("/cargo/cargo-group-all/{mirrored_prefix}"),
        &token,
    );
    the_canonical_miss(&doc_granted, "the crate behind a document-only grant");
    let direct_doc_granted = get(
        port,
        root,
        &format!("/cargo/cargo-trusted-mirror/{mirrored_prefix}"),
        &token,
    );
    the_canonical_miss(
        &direct_doc_granted,
        "the direct proxy index behind a document-only grant",
    );

    // (a) A grant on the CRATE exposes exactly its line: 1.0.0 appears,
    // 2.0.0 stays hidden — on BOTH the group and the direct proxy path.
    the_promotion(
        &deployment,
        port,
        &token,
        "cargo-trusted-mirror",
        "hodei-trusted-mirrored/-/hodei-trusted-mirrored-1.0.0.crate",
        &mirrored_one_cksum,
    );
    let promoted = get(
        port,
        root,
        &format!("/cargo/cargo-group-all/{mirrored_prefix}"),
        &token,
    );
    assert_eq!(
        promoted.status, 200,
        "the promoted crate did not appear: {}",
        promoted.status
    );
    let promoted_body = String::from_utf8_lossy(&promoted.body).into_owned();
    assert!(
        promoted_body.contains("\"vers\":\"1.0.0\"")
            && !promoted_body.contains("\"vers\":\"2.0.0\""),
        "the group did not expose exactly the promoted line:\n{promoted_body}"
    );
    let direct_promoted = get(
        port,
        root,
        &format!("/cargo/cargo-trusted-mirror/{mirrored_prefix}"),
        &token,
    );
    assert_eq!(
        direct_promoted.status, 200,
        "the direct proxy index did not expose the promoted crate: {}",
        direct_promoted.status
    );
    let direct_promoted_body = String::from_utf8_lossy(&direct_promoted.body).into_owned();
    assert!(
        direct_promoted_body.contains("\"vers\":\"1.0.0\"")
            && !direct_promoted_body.contains("\"vers\":\"2.0.0\""),
        "the direct proxy index did not filter by crate checksum:\n{direct_promoted_body}"
    );

    // The promoted version downloads through the group with its real
    // bytes; the unpromoted one is refused on the direct path with the
    // canonical verdict.
    let downloaded = get(
        port,
        root,
        "/cargo/cargo-group-all/api/v1/crates/hodei-trusted-mirrored/1.0.0/download",
        &token,
    );
    assert_eq!(downloaded.status, 200, "{}", downloaded.status);
    assert_eq!(
        downloaded.body, mirrored_one,
        "the bytes are not the promoted ones"
    );
    let hidden_download = get(
        port,
        root,
        "/cargo/cargo-trusted-mirror/api/v1/crates/hodei-trusted-mirrored/2.0.0/download",
        &token,
    );
    the_canonical_miss(
        &hidden_download,
        "the unpromoted version on the direct path",
    );

    // (hosted) The promoted crate of the trusted HOSTED member serves
    // through the group: the line filter is by checksum, and the
    // download is admitted by the crate digest.
    the_promotion(
        &deployment,
        port,
        &token,
        "cargo-trusted-hosted",
        "hodei-trusted-own/-/hodei-trusted-own-1.0.0.crate",
        &own_cksum,
    );
    let own_promoted = get(
        port,
        root,
        &format!("/cargo/cargo-group-all/{own_prefix}"),
        &token,
    );
    assert_eq!(
        own_promoted.status, 200,
        "the promoted hosted crate did not appear: {}",
        own_promoted.status
    );
    assert!(
        String::from_utf8_lossy(&own_promoted.body).contains("\"vers\":\"1.0.0\""),
        "the composed line is not the promoted one"
    );
    let own_download = get(
        port,
        root,
        "/cargo/cargo-group-all/api/v1/crates/hodei-trusted-own/1.0.0/download",
        &token,
    );
    assert_eq!(own_download.status, 200, "{}", own_download.status);
    let direct_hosted_promoted = get(
        port,
        root,
        &format!("/cargo/cargo-trusted-hosted/{own_prefix}"),
        &token,
    );
    assert_eq!(
        direct_hosted_promoted.status, 200,
        "the direct trusted hosted index did not serve the promoted crate"
    );
    // Once promoted, the trusted hosted holder is visible to the caller, so
    // the direct open proxy names it in the reservation conflict.
    let visible_reservation = get(
        port,
        root,
        &format!("/cargo/cargo-open-proxy/{own_prefix}"),
        &token,
    );
    assert_eq!(
        visible_reservation.status, 409,
        "the now-promoted holder was not named on the proxy: {}",
        visible_reservation.status
    );
    assert!(
        String::from_utf8_lossy(&visible_reservation.body).contains("cargo-trusted-hosted"),
        "the reservation conflict does not name the now-visible trusted holder"
    );

    // Warm the shared crate on the trusted mirror (cached while hidden),
    // then promote its crate digest: precedence comes back, and the FIRST
    // member serves it again.
    let direct_shared_hidden = get(
        port,
        root,
        "/cargo/cargo-trusted-mirror/api/v1/crates/hodei-shared-trusted/1.0.0/download",
        &token,
    );
    the_canonical_miss(
        &direct_shared_hidden,
        "the unpromoted shared crate on the direct mirror path",
    );
    the_promotion(
        &deployment,
        port,
        &token,
        "cargo-trusted-mirror",
        "hodei-shared-trusted/-/hodei-shared-trusted-1.0.0.crate",
        &shared_cksum,
    );
    let shared_promoted = get(
        port,
        root,
        &format!("/cargo/cargo-group-all/{shared_prefix}"),
        &token,
    );
    assert_eq!(shared_promoted.status, 200, "{}", shared_promoted.status);
    assert_eq!(
        shared_promoted.header("x-hodei-resolved-from").as_deref(),
        Some("cargo-trusted-mirror"),
        "the admitted line of the first member did not win the precedence back"
    );
    support::stop(&mut service);
}

#[test]
fn a_trusted_proxy_hides_unadmitted_contradictions_on_index_and_download() {
    require_cargo();
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    // An upstream index declares TWO contradictory lines for version 1.0.0:
    // checksum A (whose honest bytes the upstream serves) and checksum B
    // (unadmitted). Neither line may leak when unpromoted, and promoting A
    // alone must serve A cleanly on index and download alike (direct + group).
    let bytes_a = the_packed_bytes(root, "hodei-trusted-twin", "1.0.0");
    let cksum_a = the_cksum(&bytes_a);
    let cksum_b = the_cksum(&[0xBBu8; 64]);
    let prefix = hodei_catalog::cargo::Route::index_path("hodei-trusted-twin").expect("a name");
    let document = an_index_document(&[
        an_index_line("hodei-trusted-twin", "1.0.0", &cksum_a, false),
        an_index_line("hodei-trusted-twin", "1.0.0", &cksum_b, false),
    ]);
    let upstream = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        pages.insert(format!("/{prefix}"), document.clone());
        pages.insert(
            "/files/hodei-trusted-twin/1.0.0.crate".to_string(),
            bytes_a.clone(),
        );
        (pages, Vec::new())
    });

    deployment.seed_repositories(&[serde_json::json!({
        "key": "cargo-trusted-mirror",
        "format": "cargo",
        "proxy": a_proxy(upstream.port),
        "trusted": true,
    })]);
    the_group(
        &deployment,
        "cargo-group-trusted",
        &["cargo-trusted-mirror"],
    );
    stage_cached_crate(
        &deployment,
        "cargo-trusted-mirror",
        "hodei-trusted-twin",
        "1.0.0",
        &bytes_a,
    );

    let token = support::token(FIRST_ACCOUNT, "alice");
    let policy = hodei_trust_policy::TrustPolicy::new("default", "1", Vec::new());
    let policy_path = root.join("trust-policy.json");
    std::fs::write(
        &policy_path,
        serde_json::to_vec(&policy).expect("the trust policy serializes"),
    )
    .expect("the trust policy is written");
    let mut service = deployment.start(&[
        (
            "HODEI_TRUST__POLICY_FILE",
            policy_path.to_string_lossy().as_ref(),
        ),
        (
            "HODEI_PROXY__ALLOWED_HOSTS",
            &allowed_hosts(&[upstream.port]),
        ),
    ]);
    let port = service.port;

    // Case (b): NEITHER A nor B promoted -> index AND download are both
    // byte-identical canonical 404 on direct AND group (never 409 leaking
    // the version or either checksum).
    let direct_idx = get(
        port,
        root,
        &format!("/cargo/cargo-trusted-mirror/{prefix}"),
        &token,
    );
    the_canonical_miss(&direct_idx, "unpromoted contradictory direct index");
    let direct_dl = get(
        port,
        root,
        "/cargo/cargo-trusted-mirror/api/v1/crates/hodei-trusted-twin/1.0.0/download",
        &token,
    );
    the_canonical_miss(&direct_dl, "unpromoted contradictory direct download");
    assert_eq!(direct_idx.body, direct_dl.body);

    let group_idx = get(
        port,
        root,
        &format!("/cargo/cargo-group-trusted/{prefix}"),
        &token,
    );
    the_canonical_miss(&group_idx, "unpromoted contradictory group index");
    let group_dl = get(
        port,
        root,
        "/cargo/cargo-group-trusted/api/v1/crates/hodei-trusted-twin/1.0.0/download",
        &token,
    );
    the_canonical_miss(&group_dl, "unpromoted contradictory group download");
    assert_eq!(group_idx.body, group_dl.body);
    assert_eq!(group_idx.body, direct_idx.body);

    // Case (a): ONLY A promoted -> index announces A (never B) and download
    // serves A (never 409 naming hidden B), on BOTH direct and group.
    the_promotion(
        &deployment,
        port,
        &token,
        "cargo-trusted-mirror",
        "hodei-trusted-twin/-/hodei-trusted-twin-1.0.0.crate",
        &cksum_a,
    );
    for repo in ["cargo-trusted-mirror", "cargo-group-trusted"] {
        let idx = get(port, root, &format!("/cargo/{repo}/{prefix}"), &token);
        assert_eq!(idx.status, 200, "{repo} index failed: {}", idx.status);
        let idx_body = String::from_utf8_lossy(&idx.body).into_owned();
        assert!(
            idx_body.contains(&cksum_a) && !idx_body.contains(&cksum_b),
            "{repo} index exposed hidden checksum B or dropped A:\n{idx_body}"
        );
        let dl = get(
            port,
            root,
            &format!("/cargo/{repo}/api/v1/crates/hodei-trusted-twin/1.0.0/download"),
            &token,
        );
        assert_eq!(
            dl.status,
            200,
            "{repo} download failed instead of serving admitted A: {} {}",
            dl.status,
            String::from_utf8_lossy(&dl.body)
        );
        assert_eq!(dl.body, bytes_a, "{repo} download did not serve bytes A");
    }
    support::stop(&mut service);
}

#[test]
fn a_trusted_proxy_hides_corrupted_unadmitted_bytes_as_canonical_404() {
    require_cargo();
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    // Index declares honest checksum A, which IS promoted on the trusted
    // mirror (via an already-cached seed asset so the target path itself is
    // fetched live from upstream). The upstream serves CORRUPTED bytes X != A
    // (X is NOT promoted). On the trusted mirror, trust::admit runs BEFORE
    // the checksum discrepancy check so unadmitted X answers canonical 404
    // (never leaking a 502 oracle); on the open proxy against the exact same
    // upstream, the checksum discrepancy still fails closed with 502.
    let honest = the_packed_bytes(root, "hodei-corrupt-trusted", "1.0.0");
    let honest_cksum = the_cksum(&honest);
    let corrupted = vec![0xDEu8; 64];
    let prefix = hodei_catalog::cargo::Route::index_path("hodei-corrupt-trusted").expect("a name");
    let document = an_index_document(&[an_index_line(
        "hodei-corrupt-trusted",
        "1.0.0",
        &honest_cksum,
        false,
    )]);
    let upstream = start_upstream(|port| {
        let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
        a_cargo_upstream(&mut pages, port);
        pages.insert(format!("/{prefix}"), document.clone());
        pages.insert(
            "/files/hodei-corrupt-trusted/1.0.0.crate".to_string(),
            corrupted.clone(),
        );
        (pages, Vec::new())
    });

    deployment.seed_repositories(&[
        serde_json::json!({
            "key": "cargo-trusted-mirror",
            "format": "cargo",
            "proxy": a_proxy(upstream.port),
            "trusted": true,
        }),
        serde_json::json!({
            "key": "cargo-open-mirror",
            "format": "cargo",
            "proxy": a_proxy(upstream.port),
        }),
    ]);
    // Stage honest bytes under a distinct path on cargo-trusted-mirror so we
    // can promote digest A without short-circuiting the live fetch of
    // hodei-corrupt-trusted-1.0.0.crate from upstream.
    stage_cached_crate(
        &deployment,
        "cargo-trusted-mirror",
        "hodei-corrupt-seed",
        "1.0.0",
        &honest,
    );

    let token = support::token(FIRST_ACCOUNT, "alice");
    let policy = hodei_trust_policy::TrustPolicy::new("default", "1", Vec::new());
    let policy_path = root.join("trust-policy.json");
    std::fs::write(
        &policy_path,
        serde_json::to_vec(&policy).expect("the trust policy serializes"),
    )
    .expect("the trust policy is written");
    let mut service = deployment.start(&[
        (
            "HODEI_TRUST__POLICY_FILE",
            policy_path.to_string_lossy().as_ref(),
        ),
        (
            "HODEI_PROXY__ALLOWED_HOSTS",
            &allowed_hosts(&[upstream.port]),
        ),
    ]);
    let port = service.port;

    the_promotion(
        &deployment,
        port,
        &token,
        "cargo-trusted-mirror",
        "hodei-corrupt-seed/-/hodei-corrupt-seed-1.0.0.crate",
        &honest_cksum,
    );

    // Trusted channel: fetched blob X is unadmitted -> canonical 404 (not 502).
    let trusted_dl = get(
        port,
        root,
        "/cargo/cargo-trusted-mirror/api/v1/crates/hodei-corrupt-trusted/1.0.0/download",
        &token,
    );
    the_canonical_miss(&trusted_dl, "unadmitted corrupted bytes on a trusted proxy");

    // Open channel: exact same upstream fails closed with 502 checksum mismatch.
    let open_dl = get(
        port,
        root,
        "/cargo/cargo-open-mirror/api/v1/crates/hodei-corrupt-trusted/1.0.0/download",
        &token,
    );
    assert_eq!(
        open_dl.status, 502,
        "open proxy did not refuse corrupted bytes: {}",
        open_dl.status
    );
    support::stop(&mut service);
}
