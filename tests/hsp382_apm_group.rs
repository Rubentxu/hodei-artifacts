//! HSP-382: the **apm** group cell, over the real wire and with the real
//! client.
//!
//! The APM Registry HTTP API v1 dialect (`apm-registry`, **experimental**)
//! is spoken by a **group** repository: the client resolves the versions
//! document and the package archive of a package against a composition of
//! the members of the account, and every version is served by the member
//! that owns it.
//!
//! **The upstream is not a marketplace, and no case here pretends
//! otherwise.** The upstream of the proxy member is a **second Hodei** that
//! speaks the same dialect (its hosted modality, on its own port, with its
//! own graph namespace): a Hodei of this workspace, not a public service.
//!
//! What is proven, case by case:
//!
//! - **AC#1** — the real `apm` client (0.39.2, pinned) installs an
//!   **internal root** and a **proxy dependency** through the group; the
//!   lockfile fixes the **origin** (the URL of the group that served the
//!   archive) and the **digest** of what each member served; and the
//!   install is **replayed** with the client cache empty, the upstream
//!   gone and no external network reachable: the service answers from what
//!   it kept, and the answer says so (`x-hodei-cache`).
//! - **AC#2** — the same owner/repo/version declared with **other bytes**
//!   by two members is an explicit conflict and never a silent
//!   substitution, and a version two members declare with the **same**
//!   bytes belongs to the first member of the configured precedence; a
//!   package that the account already holds **hosted** is never resolved
//!   from an upstream; a member that **fails** stops the resolution
//!   instead of degrading to the content of another member; a member the
//!   principal cannot read is omitted without saying it exists; and the
//!   group **does not publish**.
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

/// The internal root: the package that the hosted member of the account
/// holds and publishes.
const THE_INTERNAL: &str = "acme/web-skills";
/// The version of the internal root.
const THE_INTERNAL_VERSION: &str = "1.0.0";
/// The proxy dependency: the package that the upstream of the proxy member
/// holds.
const THE_PROXY: &str = "acme/tools";
/// The version of the proxy dependency.
const THE_PROXY_VERSION: &str = "2.0.0";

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
    a_package_with_skill(manifest, "hello", skill)
}

/// A valid package whose Agent Skill has a name of its own: the skill is
/// deployed under `.apm/skills/<name>/SKILL.md`, so two packages of the
/// same project do not deploy over each other.
fn a_package_with_skill(manifest: &str, name: &str, skill: &[u8]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    with_entry(&mut writer, "apm.yml", manifest.as_bytes());
    with_entry(&mut writer, &format!(".apm/skills/{name}/SKILL.md"), skill);
    with_entry(&mut writer, "README.md", b"# a package of the suite\n");
    writer.finish().expect("the zip").into_inner()
}

/// The sha256 of the bytes, lowercase hex.
fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", sha2::Sha256::digest(bytes))
}

// ---------------------------------------------------------------------------
// The repositories of the suite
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
///
/// The credential is the one the upstream demands, and it is **not** the
/// credential of the client: the client of the group never travels to the
/// upstream of a member.
fn the_proxy_repository(key: &str, upstream: &str, credential: Option<&str>) -> serde_json::Value {
    let mut upstream_configuration = serde_json::json!({
        "id": "apm-upstream",
        "url": upstream,
        "scopes": ["v1/packages/"],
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

/// The credential that the upstream of a member demands: it is the one of
/// the account, and it is declared in the environment of the service.
const THE_UPSTREAM_CREDENTIAL: &str = "env:HODEI_APM_UPSTREAM_TOKEN";

/// The group of the suite: the members in the order of precedence.
fn the_group(deployment: &Deployment, key: &str, members: &[&str]) {
    deployment.seed_groups_raw(&[serde_json::json!({
        "key": key,
        "format": "apm",
        "members": members,
    })]);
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
    let mut bundle_bytes = std::fs::read(system_bundle).expect("the system CAs");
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

/// The consumer's project: the internal root and the proxy dependency, both
/// resolved through the group.
fn the_consumer_project(root: &Path, registry_url: &str) -> PathBuf {
    let project = root.join("consumer");
    std::fs::create_dir_all(&project).expect("the consumer project");
    std::fs::write(
        project.join("apm.yml"),
        format!(
            "name: consumer/app\nversion: 0.1.0\ndescription: consumes from the registry\n\n\
             dependencies:\n  apm:\n    - registry: corp-main\n      id: {THE_INTERNAL}\n      \
             version: {THE_INTERNAL_VERSION}\n    - registry: corp-main\n      id: {THE_PROXY}\n      \
             version: {THE_PROXY_VERSION}\n\nregistries:\n  corp-main:\n    url: {registry_url}\n"
        ),
    )
    .expect("the consumer manifest is written");
    project
}

/// The lockfile of a project, read as YAML.
fn the_lockfile(project: &Path) -> serde_yaml::Value {
    let lock = std::fs::read_to_string(project.join("apm.lock.yaml")).expect("the lockfile");
    serde_yaml::from_str(&lock).expect("the lockfile is a YAML document")
}

/// The entry of the lockfile of a dependency, by its identity.
///
/// The lockfile of the dialect records, for a registry dependency, the
/// `source`, the `registry`, the `version`, the `resolved_url` (the
/// origin the archive came from) and the `resolved_hash` (the digest of
/// the archive bytes).
fn the_locked_entry(project: &Path, identity: &str) -> serde_yaml::Value {
    let lock = the_lockfile(project);
    let dependencies = lock["dependencies"]
        .as_sequence()
        .expect("the dependencies");
    let entry = dependencies
        .iter()
        .find(|entry| {
            entry["id"].as_str() == Some(identity)
                || entry["name"].as_str() == Some(identity)
                || entry["package"].as_str() == Some(identity)
        })
        .unwrap_or_else(|| {
            panic!(
                "the lockfile holds the dependency {identity}: {}",
                serde_yaml::to_string(&lock).expect("the lockfile")
            )
        });
    entry.clone()
}

// ---------------------------------------------------------------------------
// The upstream of the proxy member: a second Hodei
// ---------------------------------------------------------------------------

/// The upstream of the proxy member: a **second Hodei** that speaks the
/// same dialect, with the package the client is going to install.
struct SecondHodei {
    /// The deployment of the second Hodei: it holds its graph namespace,
    /// and the namespace lives as long as the deployment does.
    _deployment: Deployment,
    service: support::Service,
    package: Vec<u8>,
    skill: Vec<u8>,
}

impl SecondHodei {
    /// Starts the second Hodei with the hosted apm repository `skills`,
    /// holding the proxy dependency.
    fn start() -> Self {
        let deployment = Deployment::new();
        let root = deployment.directory.path().to_path_buf();
        // The skill of the proxy dependency has a name of its own: the
        // internal root of the account deploys another one, and the two
        // do not fight over the same path.
        let skill = b"---\nname: world\ndescription: says hello\n---\n\n# the proxy one\n".to_vec();
        let package =
            a_package_with_skill(&the_manifest(THE_PROXY, THE_PROXY_VERSION), "world", &skill);
        let package_path = root.join("tools-2.0.0.zip");
        std::fs::write(&package_path, &package).expect("the package is written");
        deployment.seed_apm(&[(
            "skills",
            vec![("acme", "tools", THE_PROXY_VERSION, package_path)],
        )]);
        let service = deployment.start(&[]);
        Self {
            _deployment: deployment,
            service,
            package,
            skill,
        }
    }

    /// The URL of its hosted apm repository, as the proxy declares it.
    fn the_upstream_url(&self) -> String {
        format!("http://127.0.0.1:{}/apm/skills", self.service.port)
    }
}

// ---------------------------------------------------------------------------
// AC#1: the native client through the group
// ---------------------------------------------------------------------------

/// AC#1 with the real client, pinned (`apm` 0.39.2 via mise): the client
/// installs an **internal root** and a **proxy dependency** through the
/// group, and the lockfile fixes the origin and the digest of each one.
#[test]
fn the_real_apm_client_installs_an_internal_root_and_a_proxy_dependency_through_the_group() {
    the_client_tools_or_panic();
    let mut upstream = SecondHodei::start();
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    // The internal root: the hosted member of the account publishes it.
    let internal_skill = b"---\nname: hello\ndescription: says hello\n---\n\n# the internal one\n";
    let internal = a_package(
        &the_manifest(THE_INTERNAL, THE_INTERNAL_VERSION),
        internal_skill,
    );
    let internal_path = root.join("web-skills-1.0.0.zip");
    std::fs::write(&internal_path, &internal).expect("the package is written");
    deployment.seed_apm(&[(
        "internal",
        vec![("acme", "web-skills", THE_INTERNAL_VERSION, internal_path)],
    )]);
    // The proxy member: it resolves against the second Hodei.
    deployment.seed_repositories(&[the_proxy_repository(
        "mirror",
        &upstream.the_upstream_url(),
        Some(THE_UPSTREAM_CREDENTIAL),
    )]);
    // The group: the hosted member first, the proxy member second.
    the_group(&deployment, "all", &["internal", "mirror"]);

    let alice = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[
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

    // The client speaks TLS: the bridge is in front of the service.
    let (bridge, bundle) = the_tls_bridge(&root.join("bridge"), service.port);
    let registry_url = format!("https://127.0.0.1:{}/apm/all", bridge.port);
    let client_home = root.join("client-home");
    std::fs::create_dir_all(&client_home).expect("the client home");
    std::fs::copy(&bundle, client_home.join("ca-bundle.pem")).expect("the bundle of the client");
    the_client_setup(&client_home, &registry_url, &alice);
    let consumer = the_consumer_project(&root, &registry_url);

    // AC: the real install, through the group, of the internal root and of
    // the proxy dependency.
    let installed = apm_run(
        &client_home,
        &consumer,
        &["-v", "install", "--target", "agent-skills"],
    )
    .expect("the real apm install through the group succeeds");
    assert!(
        installed.contains("Installed 2 APM dependencies"),
        "the install reports the two dependencies: {installed}"
    );

    // What is deployed is what each member holds: the skill of the
    // internal root is the one the hosted member published, and the skill
    // of the proxy dependency is the one the upstream holds.
    let deployed = consumer.join(".agents/skills/hello/SKILL.md");
    assert!(deployed.is_file(), "the skill is deployed: {installed}");
    assert_eq!(
        support::sha256_of(&deployed),
        sha256_hex(internal_skill),
        "the deployed skill is the one of the internal root"
    );
    let deployed = consumer.join(".agents/skills/world/SKILL.md");
    assert!(deployed.is_file(), "the skill is deployed: {installed}");
    assert_eq!(
        support::sha256_of(&deployed),
        sha256_hex(&upstream.skill),
        "the deployed skill is the one the upstream holds"
    );

    // The lockfile fixes the **origin** and the **digest** of each
    // dependency: the origin is the group that served the archive, and the
    // digest is the one of the bytes the member holds.
    let internal_entry = the_locked_entry(&consumer, THE_INTERNAL);
    assert_eq!(
        internal_entry["source"].as_str(),
        Some("registry"),
        "the internal root is locked as a registry dependency: {internal_entry:?}"
    );
    assert_eq!(
        internal_entry["resolved_hash"].as_str(),
        Some(format!("sha256:{}", sha256_hex(&internal)).as_str()),
        "the lockfile pins the digest of the internal root: {internal_entry:?}"
    );
    let internal_url = internal_entry["resolved_url"].as_str().unwrap_or_default();
    assert!(
        internal_url.contains("/apm/all/v1/packages/acme/web-skills/versions/1.0.0/download"),
        "the origin of the internal root is the group: {internal_url}"
    );

    let proxy_entry = the_locked_entry(&consumer, THE_PROXY);
    assert_eq!(
        proxy_entry["source"].as_str(),
        Some("registry"),
        "the proxy dependency is locked as a registry dependency: {proxy_entry:?}"
    );
    assert_eq!(
        proxy_entry["resolved_hash"].as_str(),
        Some(format!("sha256:{}", sha256_hex(&upstream.package)).as_str()),
        "the lockfile pins the digest of the proxy dependency: {proxy_entry:?}"
    );
    let proxy_url = proxy_entry["resolved_url"].as_str().unwrap_or_default();
    assert!(
        proxy_url.contains("/apm/all/v1/packages/acme/tools/versions/2.0.0/download"),
        "the origin of the proxy dependency is the group: {proxy_url}"
    );

    // The versions document of the group is the composition of what the
    // members declare: the internal root comes from the hosted member and
    // the proxy dependency from the proxy member.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/all/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(answer.status, 200, "the versions document is served");
    let document: Value = serde_json::from_slice(&answer.body).expect("the versions document");
    assert_eq!(document["package"], THE_INTERNAL);
    let versions = document["versions"].as_array().expect("the versions");
    assert_eq!(versions.len(), 1, "the internal root has one version");
    assert_eq!(
        versions[0]["digest"],
        format!("sha256:{}", sha256_hex(&internal)),
        "the version carries the digest of the hosted member"
    );

    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/all/v1/packages/acme/tools/versions",
        &alice,
    );
    assert_eq!(answer.status, 200, "the versions document is served");
    let document: Value = serde_json::from_slice(&answer.body).expect("the versions document");
    assert_eq!(document["package"], THE_PROXY);
    let versions = document["versions"].as_array().expect("the versions");
    assert_eq!(versions.len(), 1, "the proxy dependency has one version");
    assert_eq!(
        versions[0]["digest"],
        format!("sha256:{}", sha256_hex(&upstream.package)),
        "the version carries the digest the upstream declared"
    );

    // The archive of each version is served by the member that owns it,
    // and the answer names that member: the group serves the bytes of the
    // member, not bytes of its own.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/all/v1/packages/acme/web-skills/versions/1.0.0/download",
        &alice,
    );
    assert_eq!(
        answer.status,
        200,
        "the archive of the internal root is served: {}",
        String::from_utf8_lossy(&answer.body)
    );
    assert_eq!(
        answer.header("x-hodei-resolved-from").as_deref(),
        Some("internal"),
        "the internal root is served by the member that owns it: {}",
        answer.headers
    );
    assert_eq!(
        sha256_hex(&answer.body),
        sha256_hex(&internal),
        "the bytes served are the ones of the hosted member"
    );

    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/all/v1/packages/acme/tools/versions/2.0.0/download",
        &alice,
    );
    assert_eq!(
        answer.status,
        200,
        "the archive of the proxy dependency is served: {}",
        String::from_utf8_lossy(&answer.body)
    );
    assert_eq!(
        answer.header("x-hodei-resolved-from").as_deref(),
        Some("mirror"),
        "the proxy dependency is served by the member that owns it: {}",
        answer.headers
    );
    assert_eq!(
        sha256_hex(&answer.body),
        sha256_hex(&upstream.package),
        "the bytes served are the ones the upstream holds"
    );

    support::stop(&mut service);
    support::stop(&mut upstream.service);
}

/// AC#1, replayed: the install is done again with the client cache empty,
/// the upstream gone and no external network reachable, and the service
/// answers from what it kept.
#[test]
fn the_group_replays_the_install_with_the_client_cache_empty_and_the_upstream_gone() {
    the_client_tools_or_panic();
    let mut upstream = SecondHodei::start();
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let internal_skill = b"---\nname: hello\ndescription: says hello\n---\n\n# the internal one\n";
    let internal = a_package(
        &the_manifest(THE_INTERNAL, THE_INTERNAL_VERSION),
        internal_skill,
    );
    let internal_path = root.join("web-skills-1.0.0.zip");
    std::fs::write(&internal_path, &internal).expect("the package is written");
    deployment.seed_apm(&[(
        "internal",
        vec![("acme", "web-skills", THE_INTERNAL_VERSION, internal_path)],
    )]);
    deployment.seed_repositories(&[the_proxy_repository(
        "mirror",
        &upstream.the_upstream_url(),
        Some(THE_UPSTREAM_CREDENTIAL),
    )]);
    the_group(&deployment, "all", &["internal", "mirror"]);

    let alice = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[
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
    let registry_url = format!("https://127.0.0.1:{}/apm/all", bridge.port);

    // The first install: it fills the cache of the service and the cache
    // of the client.
    let first_home = root.join("client-home");
    std::fs::create_dir_all(&first_home).expect("the client home");
    std::fs::copy(&bundle, first_home.join("ca-bundle.pem")).expect("the bundle of the client");
    the_client_setup(&first_home, &registry_url, &alice);
    let first_project = the_consumer_project(&root, &registry_url);
    let first = apm_run(
        &first_home,
        &first_project,
        &["-v", "install", "--target", "agent-skills"],
    )
    .expect("the first install succeeds");
    assert!(
        first.contains("Installed 2 APM dependencies"),
        "the first install reports the two dependencies: {first}"
    );

    // The upstream is gone: it is not reachable at all, and the only
    // origin the deployment may reach is that one.
    support::stop(&mut upstream.service);
    assert!(
        !std::net::TcpStream::connect(("127.0.0.1", upstream.service.port)).is_ok(),
        "the upstream does not accept connections anymore"
    );

    // The replay: a client with an **empty cache** and a project without
    // a lockfile and without the deployed files. Everything it needs has
    // to come from the service, and only through the group.
    let second_home = root.join("client-home-2");
    std::fs::create_dir_all(&second_home).expect("the client home");
    std::fs::copy(&bundle, second_home.join("ca-bundle.pem")).expect("the bundle of the client");
    the_client_setup(&second_home, &registry_url, &alice);
    std::fs::remove_dir_all(&first_project).expect("the project is removed");
    let second_project = the_consumer_project(&root, &registry_url);
    let replay = apm_run(
        &second_home,
        &second_project,
        &["-v", "install", "--target", "agent-skills"],
    )
    .expect("the replayed install succeeds with the upstream gone");
    assert!(
        replay.contains("Installed 2 APM dependencies"),
        "the replayed install reports the two dependencies: {replay}"
    );

    // What is deployed is what the group served: the skill of the proxy
    // dependency is the one the upstream holds.
    let deployed = second_project.join(".agents/skills/world/SKILL.md");
    assert!(deployed.is_file(), "the skill is deployed: {replay}");
    assert_eq!(
        support::sha256_of(&deployed),
        sha256_hex(&upstream.skill),
        "the replayed skill is the one the upstream holds"
    );
    let deployed = second_project.join(".agents/skills/hello/SKILL.md");
    assert!(deployed.is_file(), "the skill is deployed: {replay}");
    assert_eq!(
        support::sha256_of(&deployed),
        sha256_hex(internal_skill),
        "the replayed skill is the one of the internal root"
    );

    // The replayed lockfile pins the same digests and the same origin:
    // the group served the same bytes it served before.
    for (identity, digest) in [
        (THE_INTERNAL, sha256_hex(&internal)),
        (THE_PROXY, sha256_hex(&upstream.package)),
    ] {
        let entry = the_locked_entry(&second_project, identity);
        assert_eq!(
            entry["resolved_hash"].as_str(),
            Some(format!("sha256:{digest}").as_str()),
            "the replayed lockfile pins the same digest of {identity}: {entry:?}"
        );
        let url = entry["resolved_url"].as_str().unwrap_or_default();
        assert!(
            url.contains("/apm/all/"),
            "the replay happened only through the group: {url}"
        );
    }

    // The service says where the answer comes from: it is its own cache,
    // and the provenance of what it kept is named.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/all/v1/packages/acme/tools/versions",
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

    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// AC#2: the refusals of the group
// ---------------------------------------------------------------------------

/// The same owner/repo/version with **other bytes** is a conflict and not
/// a silent substitution.
///
/// Two hosted members of the account declare the same version of the same
/// package with different archives. The group refuses with an explicit
/// conflict: the bytes of a version cannot depend on which member
/// answered.
#[test]
fn the_group_refuses_a_version_that_two_members_declare_with_other_bytes() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    // The same identity and the same version, with two different archives.
    let one = a_package(
        &the_manifest(THE_INTERNAL, THE_INTERNAL_VERSION),
        VALID_SKILL_DOC,
    );
    let other = a_package(
        &the_manifest(THE_INTERNAL, THE_INTERNAL_VERSION),
        b"---\nname: hello\ndescription: says hello\n---\n\n# the other one\n",
    );
    let one_path = root.join("web-skills-1.0.0.zip");
    let other_path = root.join("web-skills-1.0.0-other.zip");
    std::fs::write(&one_path, &one).expect("the package is written");
    std::fs::write(&other_path, &other).expect("the package is written");
    deployment.seed_apm(&[
        (
            "internal-one",
            vec![("acme", "web-skills", THE_INTERNAL_VERSION, one_path)],
        ),
        (
            "internal-other",
            vec![("acme", "web-skills", THE_INTERNAL_VERSION, other_path)],
        ),
    ]);
    the_group(&deployment, "all", &["internal-one", "internal-other"]);

    let alice = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[]);

    // The document of the group is a conflict: it does not choose one of
    // the two members and serve its bytes.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/all/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(
        answer.status,
        409,
        "the version that two members declare with other bytes is a conflict: {}",
        String::from_utf8_lossy(&answer.body)
    );
    let problem: Value = serde_json::from_slice(&answer.body).expect("the problem");
    let detail = problem["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("internal-one") && detail.contains("internal-other"),
        "the explanation names the two members: {detail}"
    );
    assert!(
        !answer.body.windows(8).any(|window| window == b"the othe"),
        "the bytes of one of the members are not served"
    );

    // And the archive of that version is the same conflict: the group
    // does not serve the bytes of the member that answered first.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/all/v1/packages/acme/web-skills/versions/1.0.0/download",
        &alice,
    );
    assert_eq!(
        answer.status,
        409,
        "the archive of the contested version is a conflict too: {}",
        String::from_utf8_lossy(&answer.body)
    );

    support::stop(&mut service);
}

/// The order of the configuration is the precedence: the **first** member
/// that declares a version owns it.
///
/// Two members of the account declare the **same** version of the same
/// package with the **same** bytes: there is nothing to refuse, and the
/// version belongs to the first member of the configured precedence, not
/// to the last one that answered.
#[test]
fn the_first_member_in_the_precedence_owns_the_version() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    // The same archive, in two members of the account: the bytes agree,
    // so the version has one identity and one owner.
    let package = a_package(
        &the_manifest(THE_INTERNAL, THE_INTERNAL_VERSION),
        VALID_SKILL_DOC,
    );
    let one_path = root.join("web-skills-1.0.0-one.zip");
    let other_path = root.join("web-skills-1.0.0-other.zip");
    std::fs::write(&one_path, &package).expect("the package is written");
    std::fs::write(&other_path, &package).expect("the package is written");
    deployment.seed_apm(&[
        (
            "internal-one",
            vec![("acme", "web-skills", THE_INTERNAL_VERSION, one_path)],
        ),
        (
            "internal-two",
            vec![("acme", "web-skills", THE_INTERNAL_VERSION, other_path)],
        ),
    ]);
    // The same two members, in the two orders: the order of the
    // configuration is the only thing that changes.
    deployment.seed_groups_raw(&[
        serde_json::json!({
            "key": "all",
            "format": "apm",
            "members": ["internal-one", "internal-two"],
        }),
        serde_json::json!({
            "key": "all-reversed",
            "format": "apm",
            "members": ["internal-two", "internal-one"],
        }),
    ]);

    let alice = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[]);
    let port = service.port;

    // The document of the group composes the version once: the members
    // agree about the bytes, so there is one identity.
    let answer = the_answer(
        &deployment,
        port,
        "GET",
        "/apm/all/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(
        answer.status,
        200,
        "the versions document is served: {}",
        String::from_utf8_lossy(&answer.body)
    );
    let document: Value = serde_json::from_slice(&answer.body).expect("the versions document");
    let versions = document["versions"].as_array().expect("the versions");
    assert_eq!(
        versions.len(),
        1,
        "the version is composed once: {document:?}"
    );
    assert_eq!(
        versions[0]["digest"],
        format!("sha256:{}", sha256_hex(&package)),
        "the composed version carries the agreed digest: {document:?}"
    );

    // The archive is served by the **first** member of the configuration,
    // and the answer names the owner.
    let answer = the_answer(
        &deployment,
        port,
        "GET",
        &format!("/apm/all/v1/packages/acme/web-skills/versions/{THE_INTERNAL_VERSION}/download"),
        &alice,
    );
    assert_eq!(
        answer.status,
        200,
        "the archive is served: {}",
        String::from_utf8_lossy(&answer.body)
    );
    assert_eq!(
        answer.header("x-hodei-resolved-from").as_deref(),
        Some("internal-one"),
        "the first member of the precedence does not own the version: {}",
        answer.headers
    );
    assert_eq!(
        sha256_hex(&answer.body),
        sha256_hex(&package),
        "the bytes served are the ones the owner holds"
    );

    // And the order of the configuration is what decides: the same two
    // members in the other order own the version with the other one.
    let answer = the_answer(
        &deployment,
        port,
        "GET",
        &format!(
            "/apm/all-reversed/v1/packages/acme/web-skills/versions/{THE_INTERNAL_VERSION}/download"
        ),
        &alice,
    );
    assert_eq!(
        answer.status,
        200,
        "the archive is served: {}",
        String::from_utf8_lossy(&answer.body)
    );
    assert_eq!(
        answer.header("x-hodei-resolved-from").as_deref(),
        Some("internal-two"),
        "the order of the configuration did not change the owner: {}",
        answer.headers
    );
    assert_eq!(
        sha256_hex(&answer.body),
        sha256_hex(&package),
        "the bytes served are the ones the owner holds"
    );

    support::stop(&mut service);
}

/// A package that the account already holds **hosted** is never resolved
/// from an upstream.
///
/// The hosted member of the account published the package, and the upstream
/// of the proxy member declares the same identity with other bytes: the
/// reservation of the account wins over the precedence of every proxy
/// member, and the group serves the bytes of the hosted member.
#[test]
fn the_group_does_not_resolve_a_reserved_package_from_its_proxy_members() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let internal_skill = b"---\nname: hello\ndescription: says hello\n---\n\n# the internal one\n";
    let internal = a_package(
        &the_manifest(THE_INTERNAL, THE_INTERNAL_VERSION),
        internal_skill,
    );
    let internal_path = root.join("web-skills-1.0.0.zip");
    std::fs::write(&internal_path, &internal).expect("the package is written");
    deployment.seed_apm(&[(
        "internal",
        vec![("acme", "web-skills", THE_INTERNAL_VERSION, internal_path)],
    )]);
    // The upstream declares the same identity with **other** bytes: what
    // it says must not reach the client.
    let upstream = support::lab::Upstream::start();
    let foreign = a_package(
        &the_manifest(THE_INTERNAL, THE_INTERNAL_VERSION),
        b"---\nname: hello\ndescription: says hello\n---\n\n# the foreign one\n",
    );
    let versions: Vec<u8> = serde_json::to_vec(&serde_json::json!({
        "package": THE_INTERNAL,
        "versions": [{
            "version": THE_INTERNAL_VERSION,
            "digest": format!("sha256:{}", sha256_hex(&foreign)),
            "published_at": "2026-12-01T00:00:00Z",
            "size_bytes": foreign.len(),
        }],
    }))
    .expect("the versions document");
    upstream.put("v1/packages/acme/web-skills/versions", &versions, None);
    upstream.put(
        "v1/packages/acme/web-skills/versions/1.0.0/download",
        &foreign,
        None,
    );
    deployment.seed_repositories(&[the_proxy_repository(
        "mirror",
        &format!("http://127.0.0.1:{}/", upstream.port()),
        None,
    )]);
    the_group(&deployment, "all", &["internal", "mirror"]);

    let alice = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &the_allowed_hosts(&[upstream.port()]),
    )]);

    // The document of the group is the one of the hosted member: the
    // upstream is not asked for a package the account already published.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/all/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(answer.status, 200, "the versions document is served");
    let document: Value = serde_json::from_slice(&answer.body).expect("the versions document");
    let versions = document["versions"].as_array().expect("the versions");
    assert_eq!(versions.len(), 1, "one version is served");
    assert_eq!(
        versions[0]["digest"],
        format!("sha256:{}", sha256_hex(&internal)),
        "the version served is the one the account published"
    );
    assert_eq!(
        upstream.hits("v1/packages/acme/web-skills/versions"),
        0,
        "the upstream was not asked for a package the account holds"
    );

    // And the archive is the one of the hosted member.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/all/v1/packages/acme/web-skills/versions/1.0.0/download",
        &alice,
    );
    assert_eq!(answer.status, 200, "the archive is served");
    assert_eq!(
        sha256_hex(&answer.body),
        sha256_hex(&internal),
        "the bytes served are the ones of the hosted member"
    );
    assert_ne!(
        sha256_hex(&answer.body),
        sha256_hex(&foreign),
        "the bytes of the upstream are not served"
    );

    support::stop(&mut service);
}

/// A member that **fails** stops the composition: the group does not
/// answer with the content of another member.
///
/// The hosted member of the group works, and the upstream of the proxy
/// member is gone. The composition asks the members in the order of the
/// precedence and the failure of the proxy member stops it: the answer is
/// not the `200` of the member that works, and it is not the absence of a
/// package that nobody has either — somebody holds it, and the member
/// that holds it could not be reached.
#[test]
fn a_member_that_fails_stops_the_composition() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    // The member that works: it holds a package of its own.
    let internal_skill = b"---\nname: hello\ndescription: says hello\n---\n\n# the internal one\n";
    let internal = a_package(
        &the_manifest(THE_INTERNAL, THE_INTERNAL_VERSION),
        internal_skill,
    );
    let internal_path = root.join("web-skills-1.0.0.zip");
    std::fs::write(&internal_path, &internal).expect("the package is written");
    deployment.seed_apm(&[(
        "internal",
        vec![("acme", "web-skills", THE_INTERNAL_VERSION, internal_path)],
    )]);
    // The member that fails: its upstream holds the proxy dependency.
    let upstream = support::lab::Upstream::start();
    let foreign = a_package(
        &the_manifest(THE_PROXY, THE_PROXY_VERSION),
        b"---\nname: world\ndescription: says hello\n---\n\n# the foreign one\n",
    );
    let versions: Vec<u8> = serde_json::to_vec(&serde_json::json!({
        "package": THE_PROXY,
        "versions": [{
            "version": THE_PROXY_VERSION,
            "digest": format!("sha256:{}", sha256_hex(&foreign)),
            "published_at": "2026-12-01T00:00:00Z",
            "size_bytes": foreign.len(),
        }],
    }))
    .expect("the versions document");
    upstream.put("v1/packages/acme/tools/versions", &versions, None);
    upstream.put(
        "v1/packages/acme/tools/versions/2.0.0/download",
        &foreign,
        None,
    );
    deployment.seed_repositories(&[the_proxy_repository(
        "mirror",
        &format!("http://127.0.0.1:{}/", upstream.port()),
        None,
    )]);
    the_group(&deployment, "all", &["internal", "mirror"]);

    let alice = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &the_allowed_hosts(&[upstream.port()]),
    )]);

    // The upstream of the proxy member is gone, and it has no copy of its
    // own: the member cannot answer for the package it would hold.
    support::lab::Upstream::disconnect(&upstream);

    // The member that works still serves what it holds: the failure is
    // about the other member.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/all/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(
        answer.status,
        200,
        "the member that works does not serve what it holds: {}",
        String::from_utf8_lossy(&answer.body)
    );

    // The package of the failed member stops the composition: the answer
    // is the failure, not a document composed out of what the other
    // members hold.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/all/v1/packages/acme/tools/versions",
        &alice,
    );
    assert!(
        matches!(answer.status, 502 | 503),
        "the group answered a failed member with the status {}: {}",
        answer.status,
        String::from_utf8_lossy(&answer.body)
    );
    assert_ne!(
        answer.status,
        200,
        "the group degraded a failed member into a document: {}",
        String::from_utf8_lossy(&answer.body)
    );
    assert_ne!(
        answer.status,
        404,
        "the group answered a failed member as an absence: {}",
        String::from_utf8_lossy(&answer.body)
    );
    // And the body carries neither the content of the member that works
    // nor the content of the member that failed: the answer is the
    // failure, not a document composed out of what the other members
    // hold.
    let body = String::from_utf8_lossy(&answer.body).into_owned();
    assert!(
        !body.contains(&sha256_hex(&internal)),
        "the answer of the failed composition carries the digest of the member that works: {body}"
    );
    assert!(
        !body.contains(&sha256_hex(&foreign)),
        "the answer of the failed composition carries the digest of the member that failed: {body}"
    );
    assert!(
        !body.contains("versions"),
        "the answer of the failed composition is a document of versions: {body}"
    );
    let problem: Value = serde_json::from_str(&body).expect("the failure is a problem document");
    assert!(
        problem.get("versions").is_none(),
        "the answer of the failed composition is a document of versions: {body}"
    );
    assert!(
        !body
            .as_bytes()
            .windows(16)
            .any(|window| window == b"# the internal on"),
        "the answer of the failed composition carries the bytes of the member that works: {body}"
    );
    assert!(
        !body
            .as_bytes()
            .windows(15)
            .any(|window| window == b"# the foreign on"),
        "the answer of the failed composition carries the bytes of the member that failed: {body}"
    );

    support::stop(&mut service);
}

/// A member the principal cannot read is omitted without saying it exists.
///
/// The member holds a package that the group would serve if the principal
/// could read it. The answer of the group is the absence, byte for byte
/// the same as a package that nobody has: the group does not say that the
/// member exists.
#[test]
fn the_group_omits_a_member_the_principal_cannot_read() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let secret = a_package(
        &the_manifest("acme/secret-skills", "1.0.0"),
        VALID_SKILL_DOC,
    );
    let secret_path = root.join("secret-skills-1.0.0.zip");
    std::fs::write(&secret_path, &secret).expect("the package is written");
    deployment.seed_apm(&[(
        "secret",
        vec![("acme", "secret-skills", "1.0.0", secret_path)],
    )]);
    the_group(&deployment, "all", &["secret"]);

    // The policy of the deployment: alice may read the group, and she may
    // not read the member. The member is omitted from the walk.
    //
    // The principal is the HRN the credential carries, region included: the
    // IAM subjects of the account have no region, and a policy that names
    // another form does not match the principal that asks.
    deployment.write_policy(&format!(
        "permit(principal == Iam::User::\"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice\", action == Artifacts::Action::\"DownloadAsset\", resource == Artifacts::Repository::\"hrn:hodei:artifacts:eu:{FIRST_ACCOUNT}:repository/all\");\n"
    ));

    let alice = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[]);

    // The group does not serve the package of the member she cannot read:
    // the answer is the absence, and not a `403` that would say that the
    // member exists.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/all/v1/packages/acme/secret-skills/versions",
        &alice,
    );
    assert_eq!(
        answer.status,
        404,
        "the package of a member she cannot read is absent: {}",
        String::from_utf8_lossy(&answer.body)
    );

    // And the direct path of the member says what it says: the decision
    // is Cedar's, and it is a `403` and not an absence.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/secret/v1/packages/acme/secret-skills/versions",
        &alice,
    );
    assert_eq!(
        answer.status,
        403,
        "the direct path of the member is a denial: {}",
        String::from_utf8_lossy(&answer.body)
    );

    support::stop(&mut service);
}

/// The group does not publish.
///
/// The answer is the `405` of a repository kind that accepts no client
/// writes, and never an ambiguous absence: the package the client offers
/// is not published anywhere.
#[test]
fn the_group_refuses_the_publication_of_a_package() {
    let deployment = Deployment::new();
    // The group has a member: a group that points at nothing is a
    // misconfigured group, and the answer of a misconfigured group would
    // not be the answer of a group that refuses to publish.
    deployment.seed_apm(&[("internal", vec![])]);
    the_group(&deployment, "all", &["internal"]);
    let alice = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[]);
    let package = a_package(
        &the_manifest(THE_INTERNAL, THE_INTERNAL_VERSION),
        VALID_SKILL_DOC,
    );
    let archive = deployment.directory.path().join("offered.zip");
    std::fs::write(&archive, &package).expect("the archive is written");

    let answer = the_answer_with_body(
        &deployment,
        service.port,
        "PUT",
        "/apm/all/v1/packages/acme/web-skills/versions/1.0.0",
        &alice,
        &archive,
        "application/zip",
    );
    assert_eq!(
        answer.status,
        405,
        "the publication through a group is refused: {}",
        String::from_utf8_lossy(&answer.body)
    );

    // And nothing was published: the group holds no package.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/all/v1/packages/acme/web-skills/versions",
        &alice,
    );
    assert_eq!(answer.status, 404, "the group published nothing");

    support::stop(&mut service);
}

/// The namespace that the group reserves is never resolved from its proxy
/// members.
///
/// The group reserves the **owner** of the package: the upstream of the
/// proxy member declares a package of that owner, and the group does not
/// ask for it — a reserved namespace is the internal source of the
/// account, and never the public one. A package of another owner is
/// resolved from the same upstream, so the refusal is about the
/// reservation and not about the member.
#[test]
fn the_group_does_not_resolve_a_reserved_namespace_from_its_proxy_members() {
    let upstream = support::lab::Upstream::start();
    let deployment = Deployment::new();
    // The hosted member of the group: it publishes nothing, and the
    // reservation of the namespace is what protects it.
    deployment.seed_apm(&[("internal", vec![])]);
    // The upstream declares a package of the reserved owner and one of
    // another owner.
    let reserved = a_package(&the_manifest(THE_PROXY, THE_PROXY_VERSION), VALID_SKILL_DOC);
    let other = a_package(
        &the_manifest("other/tools", THE_PROXY_VERSION),
        VALID_SKILL_DOC,
    );
    for (package, bytes) in [(THE_PROXY, &reserved), ("other/tools", &other)] {
        let versions: Vec<u8> = serde_json::to_vec(&serde_json::json!({
            "package": package,
            "versions": [{
                "version": THE_PROXY_VERSION,
                "digest": format!("sha256:{}", sha256_hex(bytes)),
                "published_at": "2026-12-01T00:00:00Z",
                "size_bytes": bytes.len(),
            }],
        }))
        .expect("the versions document");
        upstream.put(&format!("v1/packages/{package}/versions"), &versions, None);
        upstream.put(
            &format!("v1/packages/{package}/versions/{THE_PROXY_VERSION}/download"),
            bytes,
            None,
        );
    }
    deployment.seed_repositories(&[the_proxy_repository(
        "mirror",
        &format!("http://127.0.0.1:{}/", upstream.port()),
        None,
    )]);
    // The group reserves the namespace of the owner: the reservation is
    // judged by the name of the namespace, which for this dialect is the
    // owner of the package.
    deployment.seed_groups_raw(&[serde_json::json!({
        "key": "all",
        "format": "apm",
        "members": ["internal", "mirror"],
        "namespaces": { "reserved": ["acme"] },
    })]);

    let alice = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[(
        "HODEI_PROXY__ALLOWED_HOSTS",
        &the_allowed_hosts(&[upstream.port()]),
    )]);

    // The package of the reserved owner is not served: the answer is the
    // refusal of the reserved namespace, which names the rule and the
    // members it left out.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/all/v1/packages/acme/tools/versions",
        &alice,
    );
    assert_eq!(
        answer.status,
        403,
        "the reserved namespace was not refused with a 403: {}",
        String::from_utf8_lossy(&answer.body)
    );
    assert_eq!(
        upstream.hits("v1/packages/acme/tools/versions"),
        0,
        "the reserved namespace never reached the upstream"
    );
    // And not by the path of its archive either.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/all/v1/packages/acme/tools/versions/2.0.0/download",
        &alice,
    );
    assert_eq!(
        answer.status,
        403,
        "the archive of the reserved namespace was not refused with a 403: {}",
        String::from_utf8_lossy(&answer.body)
    );

    // A package of another owner is resolved from the same upstream: the
    // refusal is about the reservation, not about the member.
    let answer = the_answer(
        &deployment,
        service.port,
        "GET",
        "/apm/all/v1/packages/other/tools/versions",
        &alice,
    );
    assert_eq!(
        answer.status,
        200,
        "the package of an unreserved owner is served: {}",
        String::from_utf8_lossy(&answer.body)
    );
    let document: Value = serde_json::from_slice(&answer.body).expect("the versions document");
    assert_eq!(document["package"], "other/tools");
    assert_eq!(
        upstream.hits("v1/packages/other/tools/versions"),
        1,
        "the unreserved namespace reached the upstream"
    );

    support::stop(&mut service);
}

/// AC#3: the accreditation of the cell is the contract that was tested.
///
/// The dialect, the client and the suites are read from the profile of the
/// registry and not written beside it: the cell says what the release
/// serves and what proves it.
#[test]
fn the_group_cell_is_accredited_for_the_dialect_that_was_proven() {
    let cell = hodei_catalog::conformance_cell(
        hodei_catalog::RepositoryFormat::Apm,
        hodei_catalog::RepositoryMode::Group,
    );
    assert!(cell.declarable, "the apm group is declarable");
    assert!(cell.served, "the apm group is served");
    assert_eq!(cell.dialect, "apm-registry", "the dialect is the v1 one");
    assert_eq!(
        cell.status,
        hodei_catalog::conformance::Accreditation::NativeClient,
        "the cell is accredited with the real client"
    );
    assert_eq!(
        cell.evidence,
        &["hsp382_apm_group"],
        "the cell is accredited by its own suite"
    );
    assert_eq!(
        cell.native_client_evidence(),
        vec!["hsp382_apm_group"],
        "the suite drives the native client"
    );
    assert!(
        !cell.note.is_empty(),
        "the cell carries the semantics of the composition"
    );
    assert!(
        cell.cases.iter().any(|case| case.client == "apm"),
        "the cell declares a case with the native client"
    );
    assert!(
        cell.cases
            .iter()
            .all(|case| case.modality == "group" && case.suite == "hsp382_apm_group"),
        "every case of the cell is a case of the group"
    );
}
