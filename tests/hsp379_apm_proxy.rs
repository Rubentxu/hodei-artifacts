//! HSP-379: the **apm** proxy cell, over the real wire and with the real
//! client.
//!
//! The APM Registry HTTP API v1 dialect (`apm-registry`, **experimental**)
//! is spoken by a **proxy** repository: the client resolves the versions
//! document and the package archive against the upstream registry the
//! repository declares, and the service keeps the digest and the origin of
//! what it downloaded.
//!
//! **The upstream is not a marketplace, and no case here pretends
//! otherwise.** Two upstreams are used, and both are named:
//!
//! - The **native client** cases resolve against a **second Hodei** that
//!   speaks the same dialect (its hosted modality, on its own port, with
//!   its own graph namespace). It is a Hodei of this workspace, not a
//!   public service.
//! - The **protocol** cases resolve against a **contract fixture**: a
//!   local HTTP server that serves the documents of the dialect from
//!   memory and records every request (`support::lab::Upstream`). The
//!   fixture is what makes the refusals measurable — what it was asked,
//!   with which credential, and what it never received.
//!
//! What is proven, case by case:
//!
//! - **AC#1** — the real `apm` client (0.39.2, pinned) installs a package
//!   and a versioned dependency through the proxy; the service keeps the
//!   digest and the origin of what it downloaded (the receipt names the
//!   upstream, the URL it came from and the digest); and the install is
//!   **replayed** with the client cache empty and the upstream gone: the
//!   service answers from its own cache, and the answer says so
//!   (`x-hodei-cache`, `x-hodei-upstream`, `x-hodei-confirmed-at`).
//! - **AC#2** — the credential of the client never travels to the
//!   upstream; a path outside the scopes is not asked upstream; an
//!   upstream that answers with other bytes is refused; a package that
//!   breaks the limits of the dialect is refused; a publication is
//!   refused; a credential that is revoked (or absent) is denied
//!   fail-closed; a credential the upstream rejects is denied without an
//!   anonymous retry; a credential revoked **after** a successful
//!   download leaves the copy the service holds in place and the
//!   upstream unasked; a redirection to another origin is refused; and a
//!   package is never resolved against an origin that is not the declared
//!   one.
//! - **AC#3** — the cell is accredited for the dialect that was really
//!   tested (`apm-registry`, **experimental**) and with the clients that
//!   were really used (`apm` 0.39.2 and `curl`), and the conformance cell
//!   says exactly that.

mod support;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::Digest as _;
use support::lab::{Doc, Upstream};
use support::{Deployment, FIRST_ACCOUNT};

/// The seeder of the harness: the graph profile writes the catalog of the
/// deployment through the real store.
#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

// ---------------------------------------------------------------------------
// The fixtures of the dialect
// ---------------------------------------------------------------------------

/// The identity every case resolves.
const THE_PACKAGE: &str = "acme/web-skills";
/// The version every case pins.
const THE_VERSION: &str = "1.0.0";
/// The path of the versions document, as the upstream is asked for it.
const THE_VERSIONS_PATH: &str = "v1/packages/acme/web-skills/versions";
/// The path of the archive of the pinned version.
const THE_DOWNLOAD_PATH: &str = "v1/packages/acme/web-skills/versions/1.0.0/download";

/// The `apm.yml` of a package, as `apm publish` would pack it.
fn the_manifest(name: &str, version: &str) -> String {
    format!("name: {name}\nversion: {version}\ndescription: a skill package of the suite\n")
}

/// One ZIP entry, stored (the way the fixtures of the workspace are built).
fn with_entry(writer: &mut zip::ZipWriter<std::io::Cursor<Vec<u8>>>, path: &str, body: &[u8]) {
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    writer.start_file(path.to_string(), options).expect("entry");
    std::io::Write::write_all(writer, body).expect("body");
}

/// Valid SKILL.md frontmatter satisfying the B4 contract.
const VALID_SKILL_DOC: &[u8] = b"---\nname: hello\ndescription: says hello\n---\n\n# hello\n";

/// A valid package: `apm.yml` at the root and one Agent Skill.
fn a_package(manifest: &str, skill: &[u8]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    with_entry(&mut writer, "apm.yml", manifest.as_bytes());
    with_entry(&mut writer, ".apm/skills/hello/SKILL.md", skill);
    with_entry(&mut writer, "README.md", b"# web-skills\n");
    writer.finish().expect("the zip").into_inner()
}

/// A package with more entries than the dialect accepts.
///
/// The dialect refuses an archive with more than 4096 entries, and the
/// refusal has to happen on the proxy path too: the upstream may be a
/// Hodei of this workspace or not, but the bytes it delivers are served
/// only if they are a package of this dialect.
fn a_package_with_too_many_entries(manifest: &str) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    with_entry(&mut writer, "apm.yml", manifest.as_bytes());
    with_entry(&mut writer, ".apm/skills/hello/SKILL.md", VALID_SKILL_DOC);
    for index in 0..4_097 {
        with_entry(&mut writer, &format!("extra/{index}.txt"), b"x");
    }
    writer.finish().expect("the zip").into_inner()
}

/// The sha256 of the bytes, lowercase hex.
fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", sha2::Sha256::digest(bytes))
}

/// The versions document, as the upstream serves it.
fn the_versions_document(package: &str, versions: &[(&str, &str, u64)]) -> Vec<u8> {
    let entries: Vec<Value> = versions
        .iter()
        .map(|(version, digest, size)| {
            serde_json::json!({
                "version": version,
                "digest": format!("sha256:{digest}"),
                "published_at": "2026-12-01T00:00:00Z",
                "size_bytes": size,
            })
        })
        .collect();
    serde_json::to_vec(&serde_json::json!({
        "package": package,
        "versions": entries,
    }))
    .expect("the versions document")
}

// ---------------------------------------------------------------------------
// The proxy repository
// ---------------------------------------------------------------------------

/// The apm repository in proxy mode, in front of the upstream the case
/// declares.
///
/// The cache policy separates the two kinds of the dialect with the
/// configuration of the repository: the versions document is **metadata**
/// (the upstream republishes it when it publishes a version) and the
/// archive of a version is **content** (immutable by its digest). The TTL
/// is zero on purpose: every read revalidates against the upstream, and
/// that is what lets the stale copy answer when the upstream is gone.
fn the_proxy_repository(
    key: &str,
    upstream: &str,
    scopes: &[&str],
    credential: Option<&str>,
) -> serde_json::Value {
    let mut upstream_configuration = serde_json::json!({
        "id": "apm-upstream",
        "url": upstream,
        "scopes": scopes,
    });
    if let Some(credential) = credential {
        upstream_configuration["credential_ref"] =
            serde_json::Value::String(credential.to_string());
    }
    serde_json::json!({
        "key": key,
        "format": "apm",
        "proxy": {
            "upstream": upstream_configuration,
            "cache": {
                "metadata_paths": ["versions"],
                "ttl": { "metadata_secs": 0, "content_secs": 0 },
                "stale_if_error_secs": 3600,
            },
        },
    })
}

/// The apm repository in proxy mode, **without a cache configuration**.
///
/// Nothing is declared about the cache: no `metadata_paths`, no TTL and no
/// stale window. The rule of the format is the one that applies — the
/// versions document is **metadata** (the upstream republishes it when it
/// publishes a version) and the archive of a version is **content**
/// (immutable by its digest) — so the behaviour of the proxy is correct
/// without the operator having to declare anything.
fn the_proxy_repository_without_cache(
    key: &str,
    upstream: &str,
    scopes: &[&str],
) -> serde_json::Value {
    serde_json::json!({
        "key": key,
        "format": "apm",
        "proxy": {
            "upstream": {
                "id": "apm-upstream",
                "url": upstream,
                "scopes": scopes,
            },
        },
    })
}

/// The egress list that authorizes the local upstream.
fn the_allowed_hosts(ports: &[u16]) -> String {
    ports
        .iter()
        .map(|port| format!("127.0.0.1:{port};private;http"))
        .collect::<Vec<_>>()
        .join(",")
}

// ---------------------------------------------------------------------------
// The wire
// ---------------------------------------------------------------------------

/// The answer of a `curl`: the code, the headers and the body.
fn the_answer(
    deployment: &Deployment,
    port: u16,
    method: &str,
    path: &str,
    token: &str,
) -> support::Answer {
    let into = deployment.directory.path().join("answer.bin");
    support::Curl::call(port, method, path, token, None, None, Some(&into)).run()
}

/// The answer of a `curl` that publishes a body.
fn the_answer_with_body(
    deployment: &Deployment,
    port: u16,
    method: &str,
    path: &str,
    token: &str,
    body: &Path,
    content_type: &str,
) -> support::Answer {
    let into = deployment.directory.path().join("answer.bin");
    support::Curl::call(
        port,
        method,
        path,
        token,
        Some(body),
        Some(content_type),
        Some(&into),
    )
    .run()
}

/// The receipts the service says it has for a path.
///
/// The provenance endpoint of the shared surface answers for the raw and
/// the maven2 repositories only, so the receipts of an apm proxy are read
/// from the ledger that wrote them: the query names the path, and the
/// ledger answers with the upstream, the URL the content came from and
/// the digest it recorded.
fn the_receipts(deployment: &Deployment, path: &str) -> Vec<Value> {
    let Some(tenant) = deployment.graph.as_ref() else {
        panic!("the deployment has no graph namespace to read the ledger from");
    };
    let token = the_namespace_token(tenant);
    let query = format!(
        "query {{ q(func: eq(hodei.proxy.receipt.path, \"{path}\")) {{ \
           hodei.proxy.receipt.repository \
           hodei.proxy.receipt.upstream_id \
           hodei.proxy.receipt.source_url \
           hodei.proxy.receipt.digest \
           hodei.proxy.receipt.outcome \
         }} }}"
    );
    let answer = the_dql_call(&the_admin_address(tenant), Some(&token), &query);
    answer["data"]["q"].as_array().cloned().unwrap_or_default()
}

/// The admin address of the alpha the deployment talks to.
fn the_admin_address(tenant: &support::graph_profile::GraphTenant) -> String {
    std::env::var("HODEI_GRAPH_IT_ADMIN").unwrap_or_else(|_| {
        let host = tenant
            .endpoint
            .rsplit_once(':')
            .map_or(tenant.endpoint.as_str(), |(host, _)| host);
        format!("{host}:8080")
    })
}

/// The token of the namespace of the deployment.
fn the_namespace_token(tenant: &support::graph_profile::GraphTenant) -> String {
    let answer = the_admin_call(
        &the_admin_address(tenant),
        None,
        &format!(
            "mutation {{ login(userId: \"groot\", password: \"{}\", namespace: {}) {{ response {{ accessJWT }} }} }}",
            tenant.password, tenant.namespace
        ),
    );
    answer["data"]["login"]["response"]["accessJWT"]
        .as_str()
        .expect("the namespace login yields a token")
        .to_string()
}

/// One `curl` POST of a GraphQL body to the alpha `/admin`. The request
/// goes through `curl -K -` so neither the token nor the password reach
/// argv.
fn the_admin_call(address: &str, token: Option<&str>, query: &str) -> Value {
    the_dql_call_at(address, "admin", token, query)
}

/// One `curl` POST of a DQL body to the alpha `/query`.
fn the_dql_call(address: &str, token: Option<&str>, query: &str) -> Value {
    the_dql_call_at(address, "query", token, query)
}

/// One `curl` POST of a body to the alpha, at the endpoint the body
/// speaks. The request goes through `curl -K -` so neither the token nor
/// the password reach argv.
fn the_dql_call_at(address: &str, endpoint: &str, token: Option<&str>, query: &str) -> Value {
    use std::io::Write as _;
    let escape = |text: &str| text.replace('\\', "\\\\").replace('"', "\\\"");
    let body = serde_json::json!({ "query": query }).to_string();
    let mut config = format!(
        "url = \"http://{address}/{endpoint}\"\nsilent\nmax-time = 120\nheader = \"Content-Type: application/json\"\ndata = \"{}\"\n",
        escape(&body)
    );
    if let Some(token) = token {
        config.push_str(&format!(
            "header = \"X-Dgraph-AccessToken: {}\"\n",
            escape(token)
        ));
    }
    let mut child = Command::new("curl")
        .args(["-K", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("curl runs");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(config.as_bytes())
        .expect("the request is written");
    let output = child.wait_with_output().expect("curl answers");
    let value: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("the alpha answered: {:?}", output.stdout));
    if let Some(errors) = value.get("errors")
        && !errors.is_null()
    {
        panic!("the alpha rejected the request: {errors}");
    }
    value
}

// ---------------------------------------------------------------------------
// The native client
// ---------------------------------------------------------------------------

/// The version of the client the cases pin.
const THE_CLIENT_VERSION: &str = "0.39.2";

/// The result of a client run: whether it finished successfully, and
/// everything it said on stdout and stderr.
struct ClientRun {
    ok: bool,
    output: String,
}

impl ClientRun {
    /// Asserts success and returns what the client said.
    fn expect(self, what: &str) -> String {
        assert!(self.ok, "{what} failed:\n{}", self.output);
        self.output
    }
}

/// One `apm` command through mise, in `directory`, with the isolated
/// environment of its own `HOME` and cache and the CA bundle of the
/// bridge in its trust store.
fn apm_run(home: &Path, directory: &Path, args: &[&str]) -> ClientRun {
    // The tool manager's state stays where it was installed: the isolated
    // `HOME` is for the client's own configuration and cache, and without
    // the data dir pinned mise would try to install the tool again from
    // the network in every run.
    let mise_data_dir = format!(
        "{}/.local/share/mise",
        std::env::var("HOME").unwrap_or_default()
    );
    let mise_config_dir = format!("{}/.config/mise", std::env::var("HOME").unwrap_or_default());
    let output = Command::new("mise")
        .args(["exec", "apm", "--", "apm"])
        .args(args)
        .current_dir(directory)
        .env("HOME", home)
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("REQUESTS_CA_BUNDLE", home.join("ca-bundle.pem"))
        .env("SSL_CERT_FILE", home.join("ca-bundle.pem"))
        .env("MISE_DATA_DIR", &mise_data_dir)
        .env("MISE_GLOBAL_CONFIG_DIR", &mise_config_dir)
        .output()
        .expect("the apm client runs");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    ClientRun {
        ok: output.status.success(),
        output: text,
    }
}

/// Whether the tools the native cases demand are on the PATH, and that
/// the pinned client is the one mise resolves.
fn the_client_tools_or_panic() {
    for tool in ["mise", "socat", "openssl"] {
        assert!(
            Command::new(tool)
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok(),
            "the native apm cases need `{tool}` in the PATH"
        );
    }
    let version = Command::new("mise")
        .args(["exec", "apm", "--", "apm", "--version"])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    assert!(
        version.contains(THE_CLIENT_VERSION),
        "the pinned apm client is {THE_CLIENT_VERSION} (mise install apm@{THE_CLIENT_VERSION}), found: {version}"
    );
}

/// Enables the registries feature and configures the registry `corp-main`
/// in the client's isolated home: the configured URL must match the
/// destination exactly for the token to attach, and the token travels
/// only over TLS.
fn the_client_setup(home: &Path, registry_url: &str, token: &str) {
    std::fs::create_dir_all(home).expect("the client home");
    let enabled = apm_run(home, home, &["experimental", "enable", "registries"]);
    assert!(
        enabled.ok || enabled.output.contains("already enabled"),
        "the registries feature is enabled: {}",
        enabled.output
    );
    let token_set = apm_run(
        home,
        home,
        &["config", "set", "registry.corp-main.token", token],
    );
    assert!(
        token_set.ok || token_set.output.contains("already"),
        "the token is configured: {}",
        token_set.output
    );
    let url_set = apm_run(
        home,
        home,
        &["config", "set", "registry.corp-main.url", registry_url],
    );
    assert!(
        url_set.ok || url_set.output.contains("already"),
        "the registry url is configured: {}",
        url_set.output
    );
}

/// The ephemeral TLS bridge: `https` in front, the service behind.
struct Bridge {
    child: std::process::Child,
    port: u16,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Builds the self-signed certificate for the bridge and lifts `socat`
/// in front of `behind`. Returns the bridge and the CA bundle path (the
/// system CAs plus the bridge certificate) that the client's environment
/// must carry.
fn the_tls_bridge(root: &Path, behind: u16) -> (Bridge, PathBuf) {
    std::fs::create_dir_all(root).expect("the bridge directory");
    let pem = root.join("bridge.pem");
    let generated = Command::new("openssl")
        .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout"])
        .arg(&pem)
        .arg("-out")
        .arg(&pem)
        .args(["-days", "1", "-subj", "/CN=127.0.0.1"])
        .args(["-addext", "subjectAltName=IP:127.0.0.1"])
        .stderr(Stdio::piped())
        .output()
        .expect("openssl runs");
    assert!(
        generated.status.success(),
        "the bridge certificate is generated: {}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let system_bundle = [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/cert.pem",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|path| path.exists())
    .expect("a system CA bundle exists");
    let mut bundle_bytes = std::fs::read(&system_bundle).expect("the system CAs");
    bundle_bytes.push(b'\n');
    bundle_bytes.extend(std::fs::read(&pem).expect("the bridge pem"));
    let bundle = root.join("ca-bundle.pem");
    std::fs::write(&bundle, &bundle_bytes).expect("the CA bundle is written");

    let port = support::free_port();
    let child = Command::new("socat")
        .arg(format!(
            "OPENSSL-LISTEN:{port},cert={},key={},verify=0,reuseaddr,fork",
            pem.display(),
            pem.display()
        ))
        .arg(format!("TCP:127.0.0.1:{behind}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the bridge starts");
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "the TLS bridge never listened");
        std::thread::sleep(Duration::from_millis(50));
    }
    (Bridge { child, port }, bundle)
}

/// The consumer's project: a registry dependency of the published package,
/// pinned to one version.
fn the_consumer_project(root: &Path, registry_url: &str, version: &str) -> PathBuf {
    let project = root.join("consumer");
    std::fs::create_dir_all(&project).expect("the consumer project");
    std::fs::write(
        project.join("apm.yml"),
        format!(
            "name: consumer/app\nversion: 0.1.0\ndescription: consumes from the registry\n\ndependencies:\n  apm:\n    - registry: corp-main\n      id: acme/web-skills\n      version: {version}\n\nregistries:\n  corp-main:\n    url: {registry_url}\n"
        ),
    )
    .expect("the consumer manifest is written");
    project
}

/// The `resolved_hash` of the first dependency of the lockfile.
fn the_locked_hash(project: &Path) -> String {
    let lock = std::fs::read_to_string(project.join("apm.lock.yaml")).expect("the lockfile");
    lock.lines()
        .find_map(|line| {
            let (label, value) = line.split_once(':')?;
            label
                .trim()
                .eq("resolved_hash")
                .then(|| value.trim().trim_matches('"').to_string())
        })
        .expect("the lockfile records the resolved hash")
}

// ---------------------------------------------------------------------------
// AC#1: the native client through the proxy
// ---------------------------------------------------------------------------

/// The upstream of the native cases: a **second Hodei** that speaks the
/// same dialect, with the package the client is going to install.
///
/// It holds two versions of the package, so that the install proves that
/// the version the client pins is the version it gets.
struct SecondHodei {
    /// The deployment of the second Hodei: it holds its graph namespace,
    /// and the namespace lives as long as the deployment does.
    _deployment: Deployment,
    service: support::Service,
    package: Vec<u8>,
    newer: Vec<u8>,
    skill: Vec<u8>,
    newer_skill: Vec<u8>,
}

impl SecondHodei {
    /// Starts the second Hodei with the hosted apm repository `skills`.
    fn start() -> Self {
        let deployment = Deployment::new();
        let root = deployment.directory.path().to_path_buf();
        let skill =
            b"---\nname: hello\ndescription: says hello\n---\n\n# the pinned one\n".to_vec();
        let newer_skill =
            b"---\nname: hello\ndescription: says hello\n---\n\n# the newer one\n".to_vec();
        let package = a_package(&the_manifest(THE_PACKAGE, THE_VERSION), &skill);
        let newer = a_package(&the_manifest(THE_PACKAGE, "1.1.0"), &newer_skill);
        let package_path = root.join("web-skills-1.0.0.zip");
        let newer_path = root.join("web-skills-1.1.0.zip");
        std::fs::write(&package_path, &package).expect("the package is written");
        std::fs::write(&newer_path, &newer).expect("the package is written");
        deployment.seed_apm(&[(
            "skills",
            vec![
                ("acme", "web-skills", "1.0.0", package_path),
                ("acme", "web-skills", "1.1.0", newer_path),
            ],
        )]);
        let service = deployment.start(&[]);
        Self {
            _deployment: deployment,
            service,
            package,
            newer,
            skill,
            newer_skill,
        }
    }

    /// The URL of its hosted apm repository, as the proxy declares it.
    fn the_upstream_url(&self) -> String {
        format!("http://127.0.0.1:{}/apm/skills", self.service.port)
    }
}

/// AC#1 with the real client, pinned (`apm` 0.39.2 via mise): the client
/// installs a package and a versioned dependency through the proxy of a
/// second Hodei that speaks the same dialect, and the service keeps the
/// digest and the origin of what it downloaded.
#[test]
fn the_real_apm_client_installs_a_versioned_dependency_through_the_proxy() {
    the_client_tools_or_panic();
    let mut upstream = SecondHodei::start();
    let proxy = Deployment::new();
    let root = proxy.directory.path().to_path_buf();
    proxy.seed_repositories(&[the_proxy_repository(
        "mirror",
        &upstream.the_upstream_url(),
        &["v1/packages/"],
        Some("env:HODEI_APM_UPSTREAM_TOKEN"),
    )]);
    let alice = support::token(FIRST_ACCOUNT, "alice");
    let mut service = proxy.start(&[
        (
            "HODEI_PROXY__ALLOWED_HOSTS",
            &the_allowed_hosts(&[upstream.service.port]),
        ),
        (
            "HODEI_PROXY__ALLOWED_CREDENTIALS",
            "HODEI_APM_UPSTREAM_TOKEN",
        ),
        ("HODEI_APM_UPSTREAM_TOKEN", &alice),
    ]);

    // The client speaks TLS: the bridge is in front of the proxy.
    let (bridge, bundle) = the_tls_bridge(&root.join("bridge"), service.port);
    let registry_url = format!("https://127.0.0.1:{}/apm/mirror", bridge.port);
    let client_home = root.join("client-home");
    std::fs::create_dir_all(&client_home).expect("the client home");
    std::fs::copy(&bundle, client_home.join("ca-bundle.pem")).expect("the bundle of the client");
    the_client_setup(&client_home, &registry_url, &alice);
    let consumer = the_consumer_project(&root, &registry_url, THE_VERSION);

    // AC: the real install, through the proxy, of the version the client
    // pins.
    let installed = apm_run(
        &client_home,
        &consumer,
        &["-v", "install", "--target", "agent-skills"],
    )
    .expect("the real apm install through the proxy succeeds");
    assert!(
        installed.contains("Installed 1 APM dependency"),
        "the install reports the dependency: {installed}"
    );

    // What is installed is the version that was pinned, and not the
    // other one the upstream holds.
    let deployed = consumer.join(".agents/skills/hello/SKILL.md");
    assert!(deployed.is_file(), "the skill is deployed: {installed}");
    assert_eq!(
        support::sha256_of(&deployed),
        sha256_hex(&upstream.skill),
        "the deployed skill is the one of the pinned version"
    );
    assert_ne!(
        support::sha256_of(&deployed),
        sha256_hex(&upstream.newer_skill),
        "the deployed skill is not the one of the newer version"
    );

    // The lockfile pins the digest of the archive of that version: the
    // digest the client resolved is the one the upstream declared.
    let locked = the_locked_hash(&consumer);
    assert!(
        locked.ends_with(&sha256_hex(&upstream.package)),
        "the lockfile pins the digest of the pinned version: {locked}"
    );

    // The versions document the proxy serves is the upstream's, with the
    // digests the upstream declared.
    let answer = the_answer(
        &proxy,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(answer.status, 200, "the versions document is served");
    let document: Value = serde_json::from_slice(&answer.body).expect("the versions document");
    assert_eq!(document["package"], THE_PACKAGE);
    let versions = document["versions"].as_array().expect("the versions");
    assert_eq!(
        versions.len(),
        2,
        "both versions of the upstream are served"
    );
    let pinned = versions
        .iter()
        .find(|version| version["version"] == THE_VERSION)
        .expect("the pinned version");
    assert_eq!(
        pinned["digest"],
        format!("sha256:{}", sha256_hex(&upstream.package)),
        "the served document carries the digest the upstream declared"
    );
    let newer = versions
        .iter()
        .find(|version| version["version"] == "1.1.0")
        .expect("the newer version");
    assert_eq!(
        newer["digest"],
        format!("sha256:{}", sha256_hex(&upstream.newer)),
        "the served document carries the digest of the other version too"
    );

    // The service keeps the digest and the origin of what it downloaded:
    // the receipt names the upstream, the URL it came from and the digest.
    let receipts = the_receipts(&proxy, THE_DOWNLOAD_PATH);
    assert!(
        !receipts.is_empty(),
        "the service kept the receipt of the archive it downloaded"
    );
    let receipt = &receipts[0];
    assert_eq!(receipt["hodei.proxy.receipt.upstream_id"], "apm-upstream");
    assert_eq!(receipt["hodei.proxy.receipt.repository"], "mirror");
    assert_eq!(
        receipt["hodei.proxy.receipt.digest"],
        sha256_hex(&upstream.package),
        "the receipt names the digest of what was downloaded"
    );
    assert!(
        receipt["hodei.proxy.receipt.source_url"]
            .as_str()
            .unwrap_or_default()
            .ends_with(&format!("/apm/skills/{THE_DOWNLOAD_PATH}")),
        "the receipt names the URL it came from: {}",
        receipt["hodei.proxy.receipt.source_url"]
    );

    support::stop(&mut service);
    support::stop(&mut upstream.service);
}

/// AC#1, replayed: the install is done again with the client cache empty
/// and the upstream gone, and the service answers from its own cache with
/// the provenance of what it kept.
#[test]
fn the_proxy_replays_the_install_with_the_client_cache_empty_and_the_upstream_gone() {
    the_client_tools_or_panic();
    let mut upstream = SecondHodei::start();
    let proxy = Deployment::new();
    let root = proxy.directory.path().to_path_buf();
    proxy.seed_repositories(&[the_proxy_repository(
        "mirror",
        &upstream.the_upstream_url(),
        &["v1/packages/"],
        Some("env:HODEI_APM_UPSTREAM_TOKEN"),
    )]);
    let alice = support::token(FIRST_ACCOUNT, "alice");
    let mut service = proxy.start(&[
        (
            "HODEI_PROXY__ALLOWED_HOSTS",
            &the_allowed_hosts(&[upstream.service.port]),
        ),
        (
            "HODEI_PROXY__ALLOWED_CREDENTIALS",
            "HODEI_APM_UPSTREAM_TOKEN",
        ),
        ("HODEI_APM_UPSTREAM_TOKEN", &alice),
    ]);
    let (bridge, bundle) = the_tls_bridge(&root.join("bridge"), service.port);
    let registry_url = format!("https://127.0.0.1:{}/apm/mirror", bridge.port);

    // The first install: it fills the cache of the service and the cache
    // of the client.
    let first_home = root.join("client-home");
    std::fs::create_dir_all(&first_home).expect("the client home");
    std::fs::copy(&bundle, first_home.join("ca-bundle.pem")).expect("the bundle of the client");
    the_client_setup(&first_home, &registry_url, &alice);
    let first_project = the_consumer_project(&root, &registry_url, THE_VERSION);
    let first = apm_run(
        &first_home,
        &first_project,
        &["-v", "install", "--target", "agent-skills"],
    )
    .expect("the first install succeeds");
    assert!(
        first.contains("Installed 1 APM dependency"),
        "the first install reports the dependency: {first}"
    );

    // The upstream is gone: it is not reachable at all.
    support::stop(&mut upstream.service);
    assert!(
        !std::net::TcpStream::connect(("127.0.0.1", upstream.service.port)).is_ok(),
        "the upstream does not accept connections anymore"
    );

    // The replay: a client with an **empty cache** and a project without
    // a lockfile and without the deployed files. Everything it needs has
    // to come from the service.
    let second_home = root.join("client-home-2");
    std::fs::create_dir_all(&second_home).expect("the client home");
    std::fs::copy(&bundle, second_home.join("ca-bundle.pem")).expect("the bundle of the client");
    the_client_setup(&second_home, &registry_url, &alice);
    std::fs::remove_dir_all(&first_project).expect("the project is removed");
    let second_project = the_consumer_project(&root, &registry_url, THE_VERSION);
    let replay = apm_run(
        &second_home,
        &second_project,
        &["-v", "install", "--target", "agent-skills"],
    )
    .expect("the replayed install succeeds with the upstream gone");
    assert!(
        replay.contains("Installed 1 APM dependency"),
        "the replayed install reports the dependency: {replay}"
    );
    let deployed = second_project.join(".agents/skills/hello/SKILL.md");
    assert!(deployed.is_file(), "the skill is deployed: {replay}");
    assert_eq!(
        support::sha256_of(&deployed),
        sha256_hex(&upstream.skill),
        "the replayed skill is the one of the pinned version"
    );
    // The lockfile the replay produced pins the same digest: the bytes
    // the service kept are the bytes of the upstream.
    let locked = the_locked_hash(&second_project);
    assert!(
        locked.ends_with(&sha256_hex(&upstream.package)),
        "the replayed lockfile pins the same digest: {locked}"
    );

    // The service says where the answer comes from: it is its own cache,
    // and the provenance of what it kept is named.
    let answer = the_answer(
        &proxy,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(
        answer.status,
        200,
        "the versions document is served from the cache: {}",
        String::from_utf8_lossy(&answer.body)
    );
    assert_eq!(
        answer.header("x-hodei-cache").as_deref(),
        Some("stale"),
        "the answer comes from the cache of the service: {}",
        answer.headers
    );
    assert_eq!(
        answer.header("x-hodei-upstream").as_deref(),
        Some("apm-upstream"),
        "the answer names the upstream of what it kept: {}",
        answer.headers
    );
    assert!(
        answer.header("x-hodei-confirmed-at").is_some(),
        "the answer names when the content was confirmed: {}",
        answer.headers
    );

    support::stop(&mut service);
}

/// AC#1 without a configuration of the cache: the versions document is
/// revalidated by the rule of the format, and a version published
/// upstream after the first read is seen.
///
/// The separation of the two kinds of the dialect belongs to the **format**,
/// not to the operator: a repository that declares no `cache` block still
/// treats the versions document as metadata (revalidated on every read)
/// and the archive of a version as content (immutable by its digest).
#[test]
fn the_proxy_sees_a_version_published_upstream_without_a_cache_configuration() {
    let deployment = Deployment::new();
    let upstream = Upstream::start();
    let package = a_package(&the_manifest(THE_PACKAGE, THE_VERSION), VALID_SKILL_DOC);
    upstream.put(
        THE_VERSIONS_PATH,
        &the_versions_document(
            THE_PACKAGE,
            &[(THE_VERSION, &sha256_hex(&package), package.len() as u64)],
        ),
        None,
    );
    deployment.seed_repositories(&[the_proxy_repository_without_cache(
        "mirror",
        &upstream.base(),
        &["v1/packages/"],
    )]);
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &the_allowed_hosts(&[upstream.port()]),
    )]);
    let alice = support::token(FIRST_ACCOUNT, "alice");

    // The first read: the document of the upstream, with the only version
    // it holds.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(answer.status, 200, "the versions document is served");
    let document: Value = serde_json::from_slice(&answer.body).expect("the versions document");
    assert_eq!(
        document["versions"].as_array().expect("the versions").len(),
        1,
        "the upstream holds one version: {document}"
    );

    // The upstream publishes another version.
    let newer = a_package(
        &the_manifest(THE_PACKAGE, "1.1.0"),
        b"---\nname: hello\ndescription: says hello\n---\n\n# the newer one\n",
    );
    upstream.put(
        THE_VERSIONS_PATH,
        &the_versions_document(
            THE_PACKAGE,
            &[
                (THE_VERSION, &sha256_hex(&package), package.len() as u64),
                ("1.1.0", &sha256_hex(&newer), newer.len() as u64),
            ],
        ),
        None,
    );

    // The second read: the document was revalidated (it is metadata, and
    // the rule is of the format), so the new version is offered.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(answer.status, 200, "the versions document is served");
    let document: Value = serde_json::from_slice(&answer.body).expect("the versions document");
    let versions = document["versions"].as_array().expect("the versions");
    assert_eq!(
        versions.len(),
        2,
        "the version published upstream is seen: {document}"
    );
    assert!(
        versions.iter().any(|version| version["version"] == "1.1.0"),
        "the new version is the one the upstream published: {document}"
    );
    assert_eq!(
        upstream.hits(THE_VERSIONS_PATH),
        2,
        "the upstream was asked twice: the document was revalidated"
    );

    support::stop(&mut service);
}

/// A well-formed document with nothing published is served as it is.
///
/// The upstream holds the package and has published no version: the
/// document is well-formed and the answer is a `200` with an **empty**
/// list. The proxy does not turn "nothing published" into an absence:
/// the client reads what the upstream declares.
#[test]
fn the_proxy_serves_an_empty_versions_document_when_the_upstream_has_nothing_published() {
    let deployment = Deployment::new();
    let upstream = Upstream::start();
    upstream.put(
        THE_VERSIONS_PATH,
        &the_versions_document(THE_PACKAGE, &[]),
        None,
    );
    deployment.seed_repositories(&[the_proxy_repository_without_cache(
        "mirror",
        &upstream.base(),
        &["v1/packages/"],
    )]);
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &the_allowed_hosts(&[upstream.port()]),
    )]);
    let alice = support::token(FIRST_ACCOUNT, "alice");

    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(
        answer.status,
        200,
        "the empty document is served: {}",
        String::from_utf8_lossy(&answer.body)
    );
    let document: Value = serde_json::from_slice(&answer.body).expect("the versions document");
    assert_eq!(
        document["package"], THE_PACKAGE,
        "the document names the package"
    );
    assert!(
        document["versions"]
            .as_array()
            .expect("the versions")
            .is_empty(),
        "the list is empty: {document}"
    );

    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// AC#2: the refusals of the proxy
// ---------------------------------------------------------------------------

/// A path that is outside the scopes is not asked upstream.
///
/// The scopes of the configuration are the paths that may be asked: a
/// package that is not under them is a `404` of the proxy, and the
/// upstream is never contacted.
#[test]
fn the_proxy_refuses_the_paths_outside_its_scopes_and_never_asks_the_upstream() {
    let deployment = Deployment::new();
    let upstream = Upstream::start();
    let package = a_package(&the_manifest(THE_PACKAGE, THE_VERSION), VALID_SKILL_DOC);
    upstream.put(
        THE_VERSIONS_PATH,
        &the_versions_document(
            THE_PACKAGE,
            &[(THE_VERSION, &sha256_hex(&package), package.len() as u64)],
        ),
        None,
    );
    deployment.seed_repositories(&[the_proxy_repository(
        "mirror",
        &upstream.base(),
        &["v1/packages/acme/"],
        None,
    )]);
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &the_allowed_hosts(&[upstream.port()]),
    )]);
    let alice = support::token(FIRST_ACCOUNT, "alice");

    // The path that is out of scope: the answer is the absence and the
    // upstream is not asked.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/other/web-skills/versions",
        &alice,
    );
    assert_eq!(answer.status, 404, "the path out of scope is absent");
    assert!(
        upstream.requests().is_empty(),
        "the upstream was asked for a path that is out of scope"
    );

    // The path that is in scope is served, and the upstream was asked.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(answer.status, 200, "the path in scope is served");
    assert_eq!(
        upstream.hits(THE_VERSIONS_PATH),
        1,
        "the upstream was asked for the path that is in scope"
    );

    support::stop(&mut service);
}

/// The credential of the client never travels to the upstream.
///
/// The upstream demands a credential of its own, the one the
/// configuration declares (`credential_ref` → `env:NAME`, read at that
/// moment and only for that origin). What the client sent is not it.
#[test]
fn the_proxy_never_sends_the_credential_of_the_client_to_the_upstream() {
    let deployment = Deployment::new();
    let upstream = Upstream::start();
    let package = a_package(&the_manifest(THE_PACKAGE, THE_VERSION), VALID_SKILL_DOC);
    upstream.put(
        THE_VERSIONS_PATH,
        &the_versions_document(
            THE_PACKAGE,
            &[(THE_VERSION, &sha256_hex(&package), package.len() as u64)],
        ),
        None,
    );
    upstream.require_authorization("Bearer the-secret-of-the-upstream");
    deployment.seed_repositories(&[the_proxy_repository(
        "mirror",
        &upstream.base(),
        &["v1/packages/"],
        Some("env:HODEI_APM_UPSTREAM_TOKEN"),
    )]);
    let alice = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[
        (
            "HODEI_PROXY__ALLOWED_HOSTS",
            &the_allowed_hosts(&[upstream.port()]),
        ),
        (
            "HODEI_PROXY__ALLOWED_CREDENTIALS",
            "HODEI_APM_UPSTREAM_TOKEN",
        ),
        ("HODEI_APM_UPSTREAM_TOKEN", "the-secret-of-the-upstream"),
    ]);

    // The client authenticates with its own token: it reaches the proxy
    // and it never reaches the upstream.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(answer.status, 200, "the versions document is served");

    let seen = upstream.requests();
    assert_eq!(seen.len(), 1, "the upstream was asked once");
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some("Bearer the-secret-of-the-upstream"),
        "the credential that travelled is the one the configuration declares"
    );
    assert!(
        !seen[0]
            .authorization
            .as_deref()
            .unwrap_or_default()
            .contains(&alice),
        "the credential of the client never travelled to the upstream"
    );
    assert!(
        !deployment.the_log().contains(&alice),
        "the credential of the client is not in the log of the service"
    );

    support::stop(&mut service);
}

/// An upstream that answers with other bytes is refused.
///
/// The digest of the archive is the one the versions document declared:
/// bytes that are not those are neither published nor served.
#[test]
fn the_proxy_refuses_an_upstream_that_answers_with_other_bytes() {
    let deployment = Deployment::new();
    let upstream = Upstream::start();
    let package = a_package(&the_manifest(THE_PACKAGE, THE_VERSION), VALID_SKILL_DOC);
    let other = a_package(&the_manifest(THE_PACKAGE, THE_VERSION), b"other bytes");
    // The document declares the digest of one archive and the upstream
    // delivers another one.
    upstream.put(
        THE_VERSIONS_PATH,
        &the_versions_document(
            THE_PACKAGE,
            &[(THE_VERSION, &sha256_hex(&package), package.len() as u64)],
        ),
        None,
    );
    upstream.put(THE_DOWNLOAD_PATH, &other, None);
    deployment.seed_repositories(&[the_proxy_repository(
        "mirror",
        &upstream.base(),
        &["v1/packages/"],
        None,
    )]);
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &the_allowed_hosts(&[upstream.port()]),
    )]);
    let alice = support::token(FIRST_ACCOUNT, "alice");

    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/acme/web-skills/versions/1.0.0/download",
        &alice,
    );
    assert_eq!(
        answer.status,
        502,
        "the archive that is not the declared one is refused: {}",
        String::from_utf8_lossy(&answer.body)
    );
    assert!(
        !answer
            .body
            .windows(16)
            .any(|window| window == b"other bytes"),
        "the bytes that are not the declared ones are not served"
    );
    // And the receipt says that the content was withheld.
    let receipts = the_receipts(&deployment, THE_DOWNLOAD_PATH);
    assert!(
        receipts
            .iter()
            .any(|receipt| receipt["hodei.proxy.receipt.outcome"] == "quarantined"),
        "the receipt says that the content was withheld: {receipts:?}"
    );

    support::stop(&mut service);
}

/// A package that breaks the limits of the dialect is refused on the
/// proxy path too.
///
/// The upstream declares the digest of the archive it delivers, and the
/// digest is the right one: what the proxy refuses is the package
/// itself, because the dialect does not accept an archive with more
/// entries than it declares.
#[test]
fn the_proxy_refuses_a_package_that_breaks_the_limits_of_the_dialect() {
    let deployment = Deployment::new();
    let upstream = Upstream::start();
    let package = a_package_with_too_many_entries(&the_manifest(THE_PACKAGE, THE_VERSION));
    upstream.put(
        THE_VERSIONS_PATH,
        &the_versions_document(
            THE_PACKAGE,
            &[(THE_VERSION, &sha256_hex(&package), package.len() as u64)],
        ),
        None,
    );
    upstream.put(THE_DOWNLOAD_PATH, &package, None);
    deployment.seed_repositories(&[the_proxy_repository(
        "mirror",
        &upstream.base(),
        &["v1/packages/"],
        None,
    )]);
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &the_allowed_hosts(&[upstream.port()]),
    )]);
    let alice = support::token(FIRST_ACCOUNT, "alice");

    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/acme/web-skills/versions/1.0.0/download",
        &alice,
    );
    assert_eq!(
        answer.status,
        502,
        "the package that breaks the limits of the dialect is refused: {}",
        String::from_utf8_lossy(&answer.body)
    );

    support::stop(&mut service);
}

/// A proxy does not publish: the publication is refused.
///
/// The answer is the `405` of a repository kind that accepts no client
/// writes, and never an ambiguous absence: the package the client offers
/// is not published anywhere, and the upstream is never asked.
#[test]
fn the_proxy_refuses_the_publication_of_a_package() {
    let deployment = Deployment::new();
    let upstream = Upstream::start();
    deployment.seed_repositories(&[the_proxy_repository(
        "mirror",
        &upstream.base(),
        &["v1/packages/"],
        None,
    )]);
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &the_allowed_hosts(&[upstream.port()]),
    )]);
    let alice = support::token(FIRST_ACCOUNT, "alice");
    let package = a_package(&the_manifest(THE_PACKAGE, THE_VERSION), VALID_SKILL_DOC);
    let archive = deployment.directory.path().join("offered.zip");
    std::fs::write(&archive, &package).expect("the archive is written");

    let answer = the_answer_with_body(
        &deployment,
        service.port,
        "PUT",
        "/apm/mirror/v1/packages/acme/web-skills/versions/1.0.0",
        &alice,
        &archive,
        "application/zip",
    );
    assert_eq!(
        answer.status,
        405,
        "the publication through a proxy is refused: {}",
        String::from_utf8_lossy(&answer.body)
    );
    assert!(
        upstream.requests().is_empty(),
        "the upstream was asked for a publication"
    );
    // And the package was not published: the versions document of the
    // proxy is the one of the upstream, which holds nothing.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(answer.status, 404, "the upstream holds no such package");

    support::stop(&mut service);
}

/// A credential that is revoked, or that is absent, is denied fail-closed.
///
/// The repository declares a credential the service cannot provide: one
/// that the operator did not allow, and one that is allowed but is not
/// set. The request is denied explicitly and the upstream is never asked
/// with nothing. There is no anonymous retry: the upstream receives
/// **nothing** in either case.
#[test]
fn the_proxy_denies_the_request_when_the_credential_of_the_upstream_is_revoked() {
    let deployment = Deployment::new();
    let upstream = Upstream::start();
    let package = a_package(&the_manifest(THE_PACKAGE, THE_VERSION), VALID_SKILL_DOC);
    upstream.put(
        THE_VERSIONS_PATH,
        &the_versions_document(
            THE_PACKAGE,
            &[(THE_VERSION, &sha256_hex(&package), package.len() as u64)],
        ),
        None,
    );
    upstream.require_authorization("Bearer the-secret-of-the-upstream");
    // Three repositories in front of the same upstream: one with the
    // credential the operator allowed, one with a credential that is not
    // allowed at all and one with a credential that is allowed but is not
    // set.
    deployment.seed_repositories(&[
        the_proxy_repository(
            "mirror",
            &upstream.base(),
            &["v1/packages/"],
            Some("env:HODEI_APM_UPSTREAM_TOKEN"),
        ),
        the_proxy_repository(
            "revoked",
            &upstream.base(),
            &["v1/packages/"],
            Some("env:HODEI_APM_REVOKED_TOKEN"),
        ),
        the_proxy_repository(
            "absent",
            &upstream.base(),
            &["v1/packages/"],
            Some("env:HODEI_APM_ABSENT_TOKEN"),
        ),
    ]);
    let alice = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[
        (
            "HODEI_PROXY__ALLOWED_HOSTS",
            &the_allowed_hosts(&[upstream.port()]),
        ),
        (
            "HODEI_PROXY__ALLOWED_CREDENTIALS",
            "HODEI_APM_UPSTREAM_TOKEN,HODEI_APM_ABSENT_TOKEN",
        ),
        ("HODEI_APM_UPSTREAM_TOKEN", "the-secret-of-the-upstream"),
    ]);

    // The credential the operator allowed: the upstream accepts it.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(answer.status, 200, "the allowed credential is used");
    let asked = upstream.requests().len();

    // The credential that is not allowed: the request is denied and the
    // upstream is not asked at all.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/revoked/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(
        answer.status,
        502,
        "the request without a credential is denied: {}",
        String::from_utf8_lossy(&answer.body)
    );
    assert_eq!(
        upstream.requests().len(),
        asked,
        "the upstream was asked without a credential"
    );

    // The credential that is allowed but is **not set**: the secret is
    // absent, and the request is denied the same way.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/absent/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(
        answer.status,
        502,
        "the request with an absent secret is denied: {}",
        String::from_utf8_lossy(&answer.body)
    );
    assert_eq!(
        upstream.requests().len(),
        asked,
        "the upstream was asked with an absent secret"
    );

    support::stop(&mut service);
}

/// A credential the upstream rejects is denied, and there is no anonymous
/// retry.
///
/// The upstream demands a credential of its own and the service is
/// configured with **another** one: the upstream answers `401`, and the
/// proxy refuses the request. The upstream is asked **once**, with the
/// credential the configuration declares: there is no second request
/// without `Authorization`.
#[test]
fn the_proxy_refuses_an_upstream_that_rejects_the_credential_and_never_retries_without_it() {
    let deployment = Deployment::new();
    let upstream = Upstream::start();
    let package = a_package(&the_manifest(THE_PACKAGE, THE_VERSION), VALID_SKILL_DOC);
    upstream.put(
        THE_VERSIONS_PATH,
        &the_versions_document(
            THE_PACKAGE,
            &[(THE_VERSION, &sha256_hex(&package), package.len() as u64)],
        ),
        None,
    );
    upstream.require_authorization("Bearer the-secret-of-the-upstream");
    deployment.seed_repositories(&[the_proxy_repository(
        "mirror",
        &upstream.base(),
        &["v1/packages/"],
        Some("env:HODEI_APM_UPSTREAM_TOKEN"),
    )]);
    let alice = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[
        (
            "HODEI_PROXY__ALLOWED_HOSTS",
            &the_allowed_hosts(&[upstream.port()]),
        ),
        (
            "HODEI_PROXY__ALLOWED_CREDENTIALS",
            "HODEI_APM_UPSTREAM_TOKEN",
        ),
        // The secret is there and the operator allowed it, but it is not
        // the one the upstream demands.
        ("HODEI_APM_UPSTREAM_TOKEN", "the-wrong-secret"),
    ]);

    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(
        answer.status,
        502,
        "the credential the upstream rejects is denied: {}",
        String::from_utf8_lossy(&answer.body)
    );

    // The upstream was asked once, with the credential the configuration
    // declares: there is no anonymous retry.
    let seen = upstream.requests();
    assert_eq!(seen.len(), 1, "the upstream was asked once: {seen:?}");
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some("Bearer the-wrong-secret"),
        "the request carried the credential the configuration declares"
    );

    support::stop(&mut service);
}

/// The revocation of a credential **after** a successful download.
///
/// The service downloads the package with the credential it has, and the
/// credential is then revoked: the operator no longer allows the variable.
/// What the service does with the copy it holds is **measured**, not
/// assumed: the policy of the repository declares a stale window, so the
/// copy answers, and the upstream is never asked again —not even without
/// a credential.
#[test]
fn the_proxy_serves_its_own_copy_when_the_credential_is_revoked_after_the_download() {
    let deployment = Deployment::new();
    let upstream = Upstream::start();
    let package = a_package(&the_manifest(THE_PACKAGE, THE_VERSION), VALID_SKILL_DOC);
    upstream.put(
        THE_VERSIONS_PATH,
        &the_versions_document(
            THE_PACKAGE,
            &[(THE_VERSION, &sha256_hex(&package), package.len() as u64)],
        ),
        None,
    );
    upstream.put(THE_DOWNLOAD_PATH, &package, None);
    upstream.require_authorization("Bearer the-secret-of-the-upstream");
    deployment.seed_repositories(&[the_proxy_repository(
        "mirror",
        &upstream.base(),
        &["v1/packages/"],
        Some("env:HODEI_APM_UPSTREAM_TOKEN"),
    )]);
    let alice = support::token(FIRST_ACCOUNT, "alice");

    // The first service: the credential is allowed and the download
    // succeeds.
    let mut service = deployment.start(&[
        (
            "HODEI_PROXY__ALLOWED_HOSTS",
            &the_allowed_hosts(&[upstream.port()]),
        ),
        (
            "HODEI_PROXY__ALLOWED_CREDENTIALS",
            "HODEI_APM_UPSTREAM_TOKEN",
        ),
        ("HODEI_APM_UPSTREAM_TOKEN", "the-secret-of-the-upstream"),
    ]);
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/acme/web-skills/versions/1.0.0/download",
        &alice,
    );
    assert_eq!(
        answer.status,
        200,
        "the download succeeds with the credential: {}",
        String::from_utf8_lossy(&answer.body)
    );
    let asked = upstream.requests().len();
    assert!(asked > 0, "the upstream was asked for the download");

    // The credential is revoked: the operator no longer allows the
    // variable, so the service cannot provide it.
    support::stop(&mut service);
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &the_allowed_hosts(&[upstream.port()]),
    )]);

    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/acme/web-skills/versions/1.0.0/download",
        &alice,
    );
    assert_eq!(
        answer.status,
        200,
        "the copy the service holds answers: {}",
        String::from_utf8_lossy(&answer.body)
    );
    assert_eq!(
        answer.header("x-hodei-cache").as_deref(),
        Some("stale"),
        "the answer is the copy the service holds: {}",
        answer.headers
    );
    assert_eq!(
        upstream.requests().len(),
        asked,
        "the upstream received nothing: the revocation is respected and there is no anonymous retry"
    );

    support::stop(&mut service);
}

/// A redirection to another origin is refused.
///
/// The redirection is not followed: the origin it names is not the origin
/// the configuration declares. The egress list allows that origin —the
/// refusal is not the egress policy's— and it is still never asked: the
/// hop is refused before it is made.
#[test]
fn the_proxy_refuses_a_redirection_to_another_origin() {
    let deployment = Deployment::new();
    let upstream = Upstream::start();
    let elsewhere = Upstream::start();
    let package = a_package(&the_manifest(THE_PACKAGE, THE_VERSION), VALID_SKILL_DOC);
    upstream.put_doc(
        THE_VERSIONS_PATH,
        Doc::new(&the_versions_document(
            THE_PACKAGE,
            &[(THE_VERSION, &sha256_hex(&package), package.len() as u64)],
        ))
        .redirect(&format!(
            "http://127.0.0.1:{}/{}",
            elsewhere.port(),
            THE_VERSIONS_PATH
        )),
    );
    deployment.seed_repositories(&[the_proxy_repository(
        "mirror",
        &upstream.base(),
        &["v1/packages/"],
        None,
    )]);
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &the_allowed_hosts(&[upstream.port(), elsewhere.port()]),
    )]);
    let alice = support::token(FIRST_ACCOUNT, "alice");

    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(
        answer.status,
        502,
        "the redirection to an origin that is not allowed is refused: {}",
        String::from_utf8_lossy(&answer.body)
    );
    // The origin the redirection named is **allowed** by the egress list
    // and is still never asked: a redirection to another origin is
    // refused before the next hop, not after it.
    assert!(
        elsewhere.requests().is_empty(),
        "the origin the redirection named received nothing"
    );

    support::stop(&mut service);
}

/// A package is never resolved against an origin that is not the declared
/// one.
///
/// The upstream does not have the package: the answer is the absence, and
/// no other origin is asked for it. The other origin is **allowed** by the
/// egress list —the proxy could have asked it— and it is never asked.
#[test]
fn the_proxy_never_resolves_a_package_against_another_origin() {
    let deployment = Deployment::new();
    let upstream = Upstream::start();
    let elsewhere = Upstream::start();
    // The upstream answers everything with a document of another package.
    upstream.put(
        THE_VERSIONS_PATH,
        &the_versions_document("other/thing", &[]),
        None,
    );
    deployment.seed_repositories(&[the_proxy_repository(
        "mirror",
        &upstream.base(),
        &["v1/packages/"],
        None,
    )]);
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &the_allowed_hosts(&[upstream.port(), elsewhere.port()]),
    )]);
    let alice = support::token(FIRST_ACCOUNT, "alice");

    // The document of another package is not the document of this one.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(
        answer.status,
        502,
        "the document of another package is refused: {}",
        String::from_utf8_lossy(&answer.body)
    );
    assert!(
        elsewhere.requests().is_empty(),
        "no other origin was asked for the package"
    );

    // And a package the upstream does not have is an absence, not a
    // resolution somewhere else.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/mirror/v1/packages/acme/other-skills/versions",
        &alice,
    );
    assert_eq!(answer.status, 404, "the package is absent");
    assert!(
        elsewhere.requests().is_empty(),
        "no other origin was asked for the package"
    );

    support::stop(&mut service);
}
