//! The approved stack, walked end to end (HSP-381).
//!
//! One deployment, one journey, three real clients: `mise` installs the
//! tool, `apm` installs the skill and the consumer of the MCP registry
//! obtains the versioned descriptor and the versioned artifact. The
//! journey is walked twice — the second time with an empty client cache
//! and the external network closed — and the catalog is asked what it
//! knows about what was installed: the digests, the origin, the approval
//! and the dependencies the manifests declare.
//!
//! The example of `examples/uni-approved-stack` is the input of the
//! journey, not a decoration: its `mise.lock`, its `apm.lock.yaml` and
//! the `fileSha256` of its descriptor are the pins the clients verify,
//! and a pin that does not match the bytes the deployment serves fails
//! the journey.
//!
//! Nothing that comes from a descriptor, a manifest or a skill is
//! **executed**: the tool, the skill and the package are installed and
//! verified by their digest, and the verification is the proof.

mod support;

use std::fs;
use std::io::Write as _;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};
use support::{Curl, Deployment, FIRST_ACCOUNT};

/// The tool that `mise` installs.
const TOOL: &str = "hodei-hello";
/// The version of the tool.
const TOOL_VERSION: &str = "1.0.0";
/// The raw repository that serves the release of the tool.
const RAW_REPOSITORY: &str = "releases";
/// The npm repository that serves the package of the MCP server.
const NPM_REPOSITORY: &str = "npm-hosted";
/// The APM repository that serves the skill package.
const APM_REPOSITORY: &str = "skills";
/// The owner of the skill package.
const SKILL_OWNER: &str = "acme";
/// The name of the skill package.
const SKILL_NAME: &str = "web-skills";
/// The version of the skill package.
const SKILL_VERSION: &str = "1.0.0";
/// The npm package of the MCP server.
const NPM_PACKAGE: &str = "weather-mcp";
/// The version of the npm package.
const NPM_VERSION: &str = "1.0.0";
/// The name of the MCP server, in the registry.
const MCP_SERVER: &str = "acme/weather";
/// The placeholder of the base address in the example.
const BASE_PLACEHOLDER: &str = "{{ env.HODEI_BASE_URL }}";
/// The directory of the example, in the repository.
const EXAMPLE: &str = "examples/uni-approved-stack";

/// The catalog seeder.
///
/// The seeding happens in another process: the graph holds the lock of
/// its namespace and the service is another process that has to be able
/// to open it.
#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

/// The whole journey: the three clients install what the deployment
/// approves, the catalog says what it knows, and the revocation changes
/// what resolves.
#[test]
fn the_approved_stack_is_installed_verified_and_revoked() {
    // The alpha: without it there is nothing to measure, and the suite
    // says so instead of pretending.
    support::graph_profile::skip_unless_configured();
    for tool in ["curl", "node", "npm", "socat", "openssl"] {
        require(tool);
    }
    let mise = the_mise().expect("the mise client is installed");

    let deployment = a_deployment();
    let token = support::token(FIRST_ACCOUNT, "alice");
    let port = support::free_port();
    let base = format!("http://127.0.0.1:{port}");
    let service = deployment.start_on(
        port,
        &[
            ("HODEI_SECURITY__ADMIN_API_ENABLED", "true"),
            ("HODEI_PUBLIC_URL__PUBLIC_BASE_URL", &base),
            ("HODEI_TRUST__POLICY_FILE", &the_trust_policy(&deployment)),
        ],
    );

    // ---- The producer side: the three artifacts and the descriptor. ----
    let release = the_release();
    let release_digest = sha256_of(&release);
    let skill = the_skill_package();
    let skill_digest = sha256_of(&skill);
    let skill_body = the_skill_body();
    let skill_body_digest = sha256_of(skill_body.as_bytes());

    let root = deployment.directory.path().to_path_buf();
    let release_file = root.join("release.tar.gz");
    fs::write(&release_file, &release).expect("the release is written");
    let sidecar = root.join("release.tar.gz.sha256");
    fs::write(
        &sidecar,
        format!("{release_digest}  {TOOL}-{TOOL_VERSION}-linux-x64.tar.gz\n"),
    )
    .expect("the checksum is written");
    let skill_file = root.join("skill.zip");
    fs::write(&skill_file, &skill).expect("the skill package is written");

    // The npm package is published with the **real** client: the npm
    // protocol is a contract of bytes, and a hand-written publication
    // would not prove that the client and the service agree.
    let npm_digest = publish_the_npm_package(&deployment, port, &token);
    let release_path = format!("mise/{TOOL}/{TOOL_VERSION}/{TOOL}-{TOOL_VERSION}-linux-x64.tar.gz");
    let sidecar_path = format!("{release_path}.sha256");
    let status = publish_raw(
        &release_file,
        port,
        &token,
        &release_path,
        Some(&release_digest),
    );
    assert_eq!(status, 201, "the release is published");
    let status = publish_raw(&sidecar, port, &token, &sidecar_path, None);
    assert_eq!(status, 201, "the checksum of the release is published");

    let status = publish_apm(
        &skill_file,
        port,
        &token,
        SKILL_OWNER,
        SKILL_NAME,
        SKILL_VERSION,
    );
    assert_eq!(status, 201, "the skill package is published");

    // The pins of the example are the pins of this run: a file that
    // names other bytes is a file that this journey does not accept.
    let expected = format!("sha256:{release_digest}");
    assert_eq!(
        the_pin(&rendered("mise.lock", &base), "checksum = ").as_deref(),
        Some(expected.as_str()),
        "the lockfile of the example pins the digest of the release"
    );
    let expected = format!("sha256:{skill_digest}");
    assert_eq!(
        the_pin(&rendered("apm.lock.yaml", &base), "resolved_hash: ").as_deref(),
        Some(expected.as_str()),
        "the lockfile of the example pins the digest of the skill package"
    );
    let expected = npm_digest.clone();
    assert_eq!(
        the_pin(&rendered("mcp/server.json", &base), "fileSha256\": \"").as_deref(),
        Some(expected.as_str()),
        "the descriptor of the example pins the digest of the artifact"
    );

    // The descriptor of the MCP server is the one of the example, with
    // the base address of this deployment in it.
    let descriptor_file = root.join("server.json");
    fs::write(&descriptor_file, rendered("mcp/server.json", &base))
        .expect("the descriptor is written");
    let (status, body) = publish_descriptor(&descriptor_file, port, &token);
    assert_eq!(status, 201, "the descriptor is published: {body}");

    // ---- The approval: the digests enter the trusted channel. ----
    promote(port, &token, RAW_REPOSITORY, &release_path, &release_digest);
    promote(
        port,
        &token,
        NPM_REPOSITORY,
        &format!("{NPM_PACKAGE}/-/{NPM_PACKAGE}-{NPM_VERSION}.tgz"),
        &npm_digest,
    );

    // ---- The journey: the three clients, from the example. ----
    let first = the_journey(&deployment, port, &token, &mise, &base, "first");
    // ---- The journey again: empty cache, closed network. ----
    let second = the_journey(&deployment, port, &token, &mise, &base, "second");
    assert_eq!(
        first.tool_digest, second.tool_digest,
        "the tool installs the same bytes with an empty cache"
    );
    assert_eq!(
        first.skill_digest, second.skill_digest,
        "the skill installs the same bytes with an empty cache"
    );
    assert_eq!(
        first.package_digest, second.package_digest,
        "the package downloads the same bytes with an empty cache"
    );

    // ---- The catalog: what it knows about what was installed. ----
    let view = the_package_view(port, &token, RAW_REPOSITORY, &release_path);
    assert_eq!(
        view["digest"]["value"], release_digest,
        "the catalog names the digest of the release: {view}"
    );
    assert_eq!(
        view["published"]["digest"]["value"], release_digest,
        "the publication of the release is the origin of the bytes: {view}"
    );
    assert_eq!(
        view["published"]["package_name"], release_path,
        "the publication names the asset it published: {view}"
    );
    assert_eq!(
        view["trust"]["state"], "trusted",
        "the release is approved: {view}"
    );
    assert!(
        view["trust"]["decision"]["decision_id"].is_string(),
        "the approval names the decision that granted it: {view}"
    );
    let subject = view["capsule"]["subject"]
        .as_str()
        .expect("the capsule names the subject")
        .to_string();
    let capsule = the_capsule(port, &token, &subject);
    assert_eq!(
        capsule["subject"], subject,
        "the capsule is the evidence view of the same subject: {capsule}"
    );
    assert!(
        capsule["profile"].is_object(),
        "the capsule carries the profile of the trust: {capsule}"
    );

    // The explicit dependencies of the descriptor: what it declares, and
    // not a graph of executions.
    let published = the_descriptor(port, &token);
    let package = &published["packages"][0];
    assert_eq!(
        package["registryType"], "npm",
        "the descriptor names the registry"
    );
    assert_eq!(
        package["identifier"], NPM_PACKAGE,
        "the descriptor names the package"
    );
    assert_eq!(
        package["version"], NPM_VERSION,
        "the descriptor names the version"
    );
    assert_eq!(
        package["fileSha256"], npm_digest,
        "the descriptor pins the digest of the artifact: {published}"
    );

    // The known consumers of the artifact: the servers of the registry
    // that name its digest. They are known because a manifest says so,
    // and not because something ran.
    let consumers = the_consumers(port, &token, &npm_digest);
    assert!(
        consumers.iter().any(|name| name == MCP_SERVER),
        "the MCP server that names the digest is a known consumer: {consumers:?}"
    );

    // ---- The revocation: it changes what resolves. ----
    revoke(port, &token, RAW_REPOSITORY, &release_path, &release_digest);

    // The release stops resolving: it answers as if it did not exist.
    let status = read_raw(port, &token, &release_path);
    assert_eq!(
        status, 404,
        "the revoked release does not resolve any more: {status}"
    );
    // And the client that installed it cannot install it any more.
    let refused = mise_install(&deployment, port, &token, &mise, &base, "revoked");
    assert!(
        !refused.ok,
        "the client cannot install a revoked release:\n{}",
        refused.output
    );

    // The revocation takes the release out of the trusted channel, and
    // the trusted channel is what the catalog view serves: the artifact
    // answers as if it did not exist, exactly as the content surface
    // answers.
    let status = the_package_view_status(port, &token, RAW_REPOSITORY, &release_path);
    assert_eq!(
        status, 404,
        "the revoked release does not resolve in the catalog either: {status}"
    );

    // The revocation of the approval of the npm package does not take
    // the bytes away from the open channel, but it withdraws the
    // approval: the catalog still knows the artifact, and says that the
    // approval is gone.
    revoke(
        port,
        &token,
        NPM_REPOSITORY,
        &format!("{NPM_PACKAGE}/-/{NPM_PACKAGE}-{NPM_VERSION}.tgz"),
        &npm_digest,
    );
    let view = the_package_view(
        port,
        &token,
        NPM_REPOSITORY,
        &format!("{NPM_PACKAGE}/-/{NPM_PACKAGE}-{NPM_VERSION}.tgz"),
    );
    assert_eq!(
        view["trust"]["state"], "quarantined",
        "the approval of the npm package is withdrawn: {view}"
    );
    assert_eq!(
        view["digest"]["value"], npm_digest,
        "the catalog still knows the revoked artifact: {view}"
    );
    let holders = the_holders(port, &token, &npm_digest);
    assert!(
        !holders.is_empty(),
        "the catalog still knows the revoked artifact: {holders:?}"
    );
    // And the consumer that named the digest is still consultable: the
    // revocation withdraws the approval, it does not rewrite the
    // manifests of the consumers.
    let consumers = the_consumers(port, &token, &npm_digest);
    assert!(
        consumers.iter().any(|name| name == MCP_SERVER),
        "the known consumer is still consultable after the revocation: {consumers:?}"
    );

    // ---- The evidence. ----
    let evidence = the_evidence(
        &deployment,
        &first,
        &second,
        &release_digest,
        &skill_digest,
        &npm_digest,
        &skill_body_digest,
    );
    // The generated evidence goes to the target directory, not to the
    // repository: the evidence that ships is the curated one, and this
    // is the raw material to write it.
    // A fresh persistent directory prevents two test processes from overwriting
    // each other's evidence, even outside the pipeline.
    let evidence_root = support::the_uat_root();
    fs::create_dir_all(&evidence_root).expect("the evidence root");
    let evidence_path = tempfile::Builder::new()
        .prefix("hsp381-")
        .tempdir_in(&evidence_root)
        .expect("the evidence directory")
        .keep();
    fs::write(evidence_path.join("hsp381-approved-stack.txt"), evidence)
        .expect("the evidence is written");

    drop(service);
}

// ---------------------------------------------------------------------------
// The deployment
// ---------------------------------------------------------------------------

/// The deployment of the journey.
///
/// The setup is the one of the reference suite of the registry
/// (HSP-372): the same policy, the same schema and the same seeding,
/// plus the raw repository of the release (in the **trusted** channel)
/// and the APM repository of the skill.
fn a_deployment() -> Deployment {
    let deployment = Deployment::new();
    deployment.write_policy(&the_policy());
    // The schema of the deployment has to declare the administrative
    // action: the publication of a descriptor is an administrative act,
    // and a bundle that does not declare it does not boot.
    fs::write(
        deployment.directory.path().join("schema.json"),
        fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("config/examples/schema.json"))
            .expect("the schema of the example"),
    )
    .expect("the schema is written");
    deployment.seed_npm(&[(NPM_REPOSITORY, serde_json::Value::Null)]);
    deployment.seed_trusted(&[], &[RAW_REPOSITORY]);
    deployment.seed_repositories(&[serde_json::json!({ "key": APM_REPOSITORY, "format": "apm" })]);
    deployment
}

/// The policy of the deployment.
///
/// It is the bundle of the reference suite plus the two permits that
/// decide which software deserves the trusted channel: promoting and
/// withdrawing are the acts of the operator, and the operator is alice.
fn the_policy() -> String {
    format!(
        r#"permit(principal == Iam::User::"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice", action == Admin::Action::"AccessAdminApi", resource);
permit(principal == Iam::User::"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice", action == Artifacts::Action::"CreateRepository", resource);
permit(principal == Iam::User::"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice", action == Artifacts::Action::"UploadAsset", resource);
permit(principal == Iam::User::"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice", action == Artifacts::Action::"DownloadAsset", resource);
permit(principal == Iam::User::"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice", action == Artifacts::Action::"PromoteAsset", resource);
permit(principal == Iam::User::"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice", action == Artifacts::Action::"RevokePromotion", resource);
permit(principal == Iam::User::"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice", action == Artifacts::Action::"ReadCapsule", resource);
"#
    )
}

/// A trust policy that all software satisfies: the journey measures the
/// gate, not the requirements.
fn the_trust_policy(deployment: &Deployment) -> String {
    let policy = hodei_trust_policy::TrustPolicy::new("default", "1", Vec::new());
    let path = deployment.directory.path().join("trust-policy.json");
    fs::write(&path, serde_json::to_vec(&policy).expect("the policy"))
        .expect("the policy is written");
    path.to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------
// The artifacts
// ---------------------------------------------------------------------------

/// The release of the tool: a tarball with a fixed layout, a fixed
/// timestamp and a fixed ownership, so that the digest of the example is
/// the digest of every run.
fn the_release() -> Vec<u8> {
    let script = format!("#!/bin/sh\necho \"{TOOL} {TOOL_VERSION}\"\n");
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(script.len() as u64);
    header.set_mode(0o755);
    header.set_mtime(1_700_000_000);
    header.set_uid(0);
    header.set_gid(0);
    header.set_cksum();
    builder
        .append_data(
            &mut header,
            format!("{TOOL}-{TOOL_VERSION}/bin/{TOOL}"),
            script.as_bytes(),
        )
        .expect("the entry of the release");
    let tarball = builder.into_inner().expect("the tarball is finished");
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&tarball).expect("the gzip");
    encoder.finish().expect("the gzip is finished")
}

/// The skill package: a zip with the manifest of the identity and the
/// skill, built the same way every time.
fn the_skill_package() -> Vec<u8> {
    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .last_modified_time(
                zip::DateTime::from_date_and_time(1980, 1, 1, 0, 0, 0)
                    .expect("the date of the zip"),
            )
            .unix_permissions(0o644);
        writer
            .start_file("apm.yml", options)
            .expect("the manifest of the package");
        writer
            .write_all(
                format!("name: {SKILL_OWNER}/{SKILL_NAME}\nversion: {SKILL_VERSION}\n").as_bytes(),
            )
            .expect("the manifest");
        writer
            .start_file(".apm/skills/hello/SKILL.md", options)
            .expect("the skill");
        writer
            .write_all(the_skill_body().as_bytes())
            .expect("the skill");
        writer.finish().expect("the zip is finished");
    }
    buffer.into_inner()
}

/// The body of the skill. It is a document, not a program: the journey
/// installs it and verifies its bytes, and never runs it.
fn the_skill_body() -> String {
    "---\nname: hello\ndescription: says hello\n---\n\nHello from the approved stack.\n".to_string()
}

/// The npm package, published with the real client.
///
/// Returns the digest of the tarball the client published, which is the
/// digest the descriptor of the MCP server pins.
fn publish_the_npm_package(deployment: &Deployment, port: u16, token: &str) -> String {
    let root = deployment.directory.path();
    let package_dir = root.join("npm-package");
    fs::create_dir_all(&package_dir).expect("the package directory");
    fs::write(
        package_dir.join("package.json"),
        format!(
            "{{\"name\":\"{NPM_PACKAGE}\",\"version\":\"{NPM_VERSION}\",\"main\":\"index.js\",\
             \"description\":\"a package for the consumer of the MCP registry\"}}"
        ),
    )
    .expect("package.json");
    fs::write(
        package_dir.join("index.js"),
        "module.exports = 'weather 1';\n",
    )
    .expect("index.js");

    let npmrc = root.join("npmrc");
    fs::write(
        &npmrc,
        format!(
            "registry=http://127.0.0.1:{port}/npm/{NPM_REPOSITORY}/\n\
             //127.0.0.1:{port}/npm/{NPM_REPOSITORY}/:_authToken={token}\n\
             fetch-retries=0\n\
             update-notifier=false\n"
        ),
    )
    .expect("the npmrc is written");

    let npm = the_npm().expect("the npm of the machine, without the shim");
    let published = Command::new("timeout")
        .args([
            "120",
            npm.to_str().expect("the npm"),
            "--userconfig",
            npmrc.to_str().expect("the npmrc"),
            "--globalconfig",
            root.join("no-global-config")
                .to_str()
                .expect("the global config"),
            "--cache",
            root.join("npm-cache").to_str().expect("the cache"),
            "--no-audit",
            "--no-fund",
            "--loglevel=warn",
            "--fetch-timeout=20000",
            "--fetch-retries=0",
            "publish",
            "--access",
            "public",
        ])
        .env("HOME", root.join("npm-home"))
        .current_dir(&package_dir)
        .output()
        .expect("npm runs");
    if !published.status.success() {
        eprintln!(
            "service log on npm publish failure:\n{}",
            deployment.the_log()
        );
    }
    assert!(
        published.status.success(),
        "npm publish failed:\n{}{}",
        String::from_utf8_lossy(&published.stdout),
        String::from_utf8_lossy(&published.stderr)
    );

    let tarball = root.join(format!("{NPM_PACKAGE}-{NPM_VERSION}.tgz"));
    let status = Curl::download(
        port,
        &format!("/npm/{NPM_REPOSITORY}/{NPM_PACKAGE}/-/{NPM_PACKAGE}-{NPM_VERSION}.tgz"),
        token,
        Some(&tarball),
    )
    .run();
    assert_eq!(status.status, 200, "the published tarball is served");
    sha256_of(&fs::read(&tarball).expect("the tarball"))
}

// ---------------------------------------------------------------------------
// The journey
// ---------------------------------------------------------------------------

/// What the journey observed.
struct Journey {
    /// The digest of the installed tool.
    tool_digest: String,
    /// The digest of the installed skill.
    skill_digest: String,
    /// The digest of the artifact the MCP consumer downloaded.
    package_digest: String,
}

/// The journey: the three clients, from the example of the repository.
///
/// Every run has its own sandbox —its own `HOME`, its own cache and its
/// own working directory— so the second run starts with an empty client
/// cache. The external network is closed for every run: the clients
/// only reach the deployment, which is on the loopback.
fn the_journey(
    deployment: &Deployment,
    port: u16,
    token: &str,
    mise: &Path,
    base: &str,
    name: &str,
) -> Journey {
    let sandbox = deployment.directory.path().join(format!("journey-{name}"));
    fs::create_dir_all(&sandbox).expect("the sandbox of the journey");

    // 1. `mise` installs the tool of the example.
    let installed = mise_install(deployment, port, token, mise, base, name);
    assert!(
        installed.ok,
        "the tool installs from the deployment:\n{}",
        installed.output
    );
    let tool_digest = the_installed_tool(&sandbox.join("mise"));

    // 2. `apm` installs the skill of the example.
    apm_install(deployment, port, token, base, name);
    let skill_digest = the_installed_skill(&sandbox.join("apm"));

    // 3. The consumer of the MCP registry obtains the descriptor and the
    //    artifact.
    let package_digest = mcp_consumer(deployment, port, token, base, name);

    Journey {
        tool_digest,
        skill_digest,
        package_digest,
    }
}

/// `mise` installs the tool of the example, with the lockfile of the
/// example and the credential of the deployment in the `.netrc`.
fn mise_install(
    deployment: &Deployment,
    _port: u16,
    token: &str,
    mise: &Path,
    base: &str,
    name: &str,
) -> MiseRun {
    let root = deployment
        .directory
        .path()
        .join(format!("journey-{name}"))
        .join("mise");
    for directory in ["data", "cache", "config", "state"] {
        fs::create_dir_all(root.join(directory)).expect("the mise directories");
    }
    // The example is the input of the client: its `mise.toml` and its
    // `mise.lock`, with the base address of this deployment in them.
    fs::write(root.join("mise.toml"), rendered("mise.toml", base)).expect("the mise.toml");
    fs::write(root.join("mise.lock"), rendered("mise.lock", base)).expect("the mise.lock");
    // The credential travels in the `.netrc`, and never in the config,
    // the lockfile or the command line.
    use std::os::unix::fs::PermissionsExt as _;
    let netrc = root.join(".netrc");
    fs::write(
        &netrc,
        format!("machine 127.0.0.1\nlogin hodei\npassword {token}\n"),
    )
    .expect("the .netrc is written");
    fs::set_permissions(&netrc, std::fs::Permissions::from_mode(0o600))
        .expect("the .netrc is private");

    let mise = Mise {
        root: root.clone(),
        binary: mise.to_path_buf(),
        base: base.to_string(),
    };
    // A config the consumer has not trusted is a config `mise` refuses
    // to read at all.
    mise.trust();
    // The run is returned and not asserted here: a journey that has to
    // measure a refusal needs the refusal, not a panic.
    mise.run(&["install", "--locked"])
}

/// The digest of the installed tool: the bytes of the file the client
/// put in its own directory.
fn the_installed_tool(root: &Path) -> String {
    let installs = root.join("data/installs");
    let mut found: Vec<PathBuf> = Vec::new();
    let mut stack = vec![installs.clone()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().is_some_and(|name| name == TOOL) {
                found.push(path);
            }
        }
    }
    // The client names the same install several times: the version it
    // pinned and the aliases it keeps for it. The bytes are one file,
    // and the digest of that file is what the client verifies.
    let mut digests: Vec<String> = found
        .iter()
        .map(|path| sha256_of(&fs::read(path).expect("the installed tool")))
        .collect();
    digests.sort();
    digests.dedup();
    assert_eq!(digests.len(), 1, "the tool is installed once: {found:?}");
    digests.remove(0)
}

/// `apm` installs the skill of the example, with the lockfile of the
/// example and the registry of the deployment configured.
///
/// The client refuses to send a credential over plain HTTP, so the
/// deployment is reached through a TLS bridge that this test lifts: the
/// bridge is a socket in front of the service, not another service.
fn apm_install(deployment: &Deployment, port: u16, token: &str, base: &str, name: &str) -> MiseRun {
    let root = deployment
        .directory
        .path()
        .join(format!("journey-{name}"))
        .join("apm");
    let home = root.join("home");
    fs::create_dir_all(&home).expect("the home of the client");
    let project = root.join("project");
    fs::create_dir_all(&project).expect("the project of the client");
    fs::write(project.join("apm.yml"), rendered("apm.yml", base)).expect("the apm.yml");
    fs::write(
        project.join("apm.lock.yaml"),
        rendered("apm.lock.yaml", base),
    )
    .expect("the apm.lock.yaml");

    let (bridge, bundle) = the_tls_bridge(&root, port);
    let registry = format!("https://127.0.0.1:{}/apm/{APM_REPOSITORY}", bridge.port);
    the_client_setup(&home, &registry, token, &bundle);

    // The client resolves the dependency and writes its own lockfile.
    let resolved = apm_run(
        &home,
        &project,
        &bundle,
        &["-v", "install", "--target", "agent-skills"],
    );
    assert!(
        resolved.ok,
        "the skill is installed from the registry:\n{}",
        resolved.output
    );
    let written = fs::read_to_string(project.join("apm.lock.yaml"))
        .expect("the lockfile of the client is written");
    // The lockfile of the example is the one the client resolved: the
    // pins are the same, and only the address of the archive differs,
    // because that is a property of the deployment.
    let committed = rendered("apm.lock.yaml", base);
    assert_eq!(
        the_pins_of(&written),
        the_pins_of(&committed),
        "the lockfile of the example pins what the client resolved"
    );
    // And now the client verifies the lockfile of the example against
    // the bytes the registry serves.
    fs::write(project.join("apm.lock.yaml"), &committed).expect("the lockfile is written");
    let installed = apm_run(
        &home,
        &project,
        &bundle,
        &["install", "--target", "agent-skills", "--frozen"],
    );
    assert!(
        installed.ok,
        "the skill is installed with the lockfile of the example:\n{}",
        installed.output
    );
    assert!(
        installed
            .output
            .contains("Deployed files verified against apm.lock.yaml"),
        "the client verified the deployed files against the lockfile:\n{}",
        installed.output
    );
    installed
}

/// The digest of the installed skill.
fn the_installed_skill(root: &Path) -> String {
    let skill = root.join("project/.agents/skills/hello/SKILL.md");
    assert!(
        skill.is_file(),
        "the skill is deployed: {}",
        skill.display()
    );
    sha256_of(&fs::read(&skill).expect("the installed skill"))
}

/// The consumer of the MCP registry: it discovers the server, reads the
/// descriptor, downloads the artifact and installs it with `npm`.
fn mcp_consumer(
    deployment: &Deployment,
    _port: u16,
    token: &str,
    base: &str,
    name: &str,
) -> String {
    let root = deployment
        .directory
        .path()
        .join(format!("journey-{name}"))
        .join("mcp");
    fs::create_dir_all(&root).expect("the workdir of the consumer");
    fs::create_dir_all(root.join("home")).expect("the home of the consumer");
    let consumer =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/consumer/mcp-registry-consumer.mjs");
    let output = Command::new("node")
        // The consumer speaks HTTP with `fetch`, and `fetch` does not
        // read the proxy of the environment unless it is told to: the
        // flag closes the external network for this consumer too, and
        // the loopback stays open because that is where the deployment
        // is.
        .arg("--use-env-proxy")
        .arg(&consumer)
        .env("HTTP_PROXY", "http://127.0.0.1:9")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("http_proxy", "http://127.0.0.1:9")
        .env("https_proxy", "http://127.0.0.1:9")
        .env("no_proxy", "127.0.0.1,localhost")
        .env("HODEI_BASE_URL", base)
        .env("HODEI_TOKEN", token)
        .env("HODEI_SERVER", MCP_SERVER)
        .env("HODEI_WORKDIR", &root)
        .env(
            "HODEI_NPM",
            the_npm().expect("the npm of the machine, without the shim"),
        )
        .env("HOME", root.join("home"))
        .output()
        .expect("the consumer runs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success(),
        "the consumer of the MCP registry succeeds:\n{text}"
    );
    // The report of the consumer is a JSON document on its standard
    // output; the trace of its steps goes to the standard error.
    let report: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("the report parses");
    assert_eq!(report["verdict"], "PASS", "the consumer passes: {text}");
    assert_eq!(
        report["digest_match"], true,
        "the digest the descriptor declares is the digest of the bytes: {text}"
    );
    assert_eq!(
        report["server"], MCP_SERVER,
        "the consumer found the server"
    );
    report["downloaded_sha256"]
        .as_str()
        .expect("the digest of the artifact")
        .to_string()
}

// ---------------------------------------------------------------------------
// The clients
// ---------------------------------------------------------------------------

/// A run of a client: whether it finished, and everything it said.
struct MiseRun {
    ok: bool,
    output: String,
}

/// The `mise` of the machine, or nothing.
fn the_mise() -> Option<PathBuf> {
    if let Some(binary) = std::env::var_os("HODEI_MISE_BIN") {
        let path = PathBuf::from(binary);
        if path.is_file() {
            return Some(path);
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join("mise"))
        .find(|candidate| candidate.is_file())
}

/// An isolated `mise`: its project directory, its data, cache, config and
/// state directories, and its credential in the `.netrc`.
struct Mise {
    root: PathBuf,
    binary: PathBuf,
    /// The base address of the deployment, which the example templates.
    base: String,
}

impl Mise {
    /// Trusts the project config.
    fn trust(&self) {
        let run = self.run(&["trust", &self.root.to_string_lossy()]);
        assert!(run.ok, "the project config is trusted:\n{}", run.output);
    }

    /// Runs `mise` with every directory of state inside the consumer and
    /// with the external network closed.
    fn run(&self, args: &[&str]) -> MiseRun {
        let output = Command::new(&self.binary)
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("PATH", "/usr/bin:/usr/sbin:/bin")
            .env("HOME", &self.root)
            .env("MISE_DATA_DIR", self.root.join("data"))
            .env("MISE_CACHE_DIR", self.root.join("cache"))
            .env("MISE_CONFIG_DIR", self.root.join("config"))
            .env("MISE_STATE_DIR", self.root.join("state"))
            .env("MISE_YES", "1")
            .env("HODEI_BASE_URL", &self.base)
            // The external network is closed: every request that is not
            // on the loopback fails.
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("http_proxy", "http://127.0.0.1:9")
            .env("https_proxy", "http://127.0.0.1:9")
            .env("all_proxy", "http://127.0.0.1:9")
            .env("no_proxy", "127.0.0.1,localhost")
            .output()
            .expect("mise runs");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        MiseRun {
            ok: output.status.success(),
            output: text,
        }
    }
}

/// The `apm` of the machine, through mise, in the home of the client.
fn apm_run(home: &Path, directory: &Path, bundle: &Path, args: &[&str]) -> MiseRun {
    // The tool manager's state stays where it was installed: the isolated
    // `HOME` is for the client's own configuration and cache.
    let host_home = std::env::var("HOME").unwrap_or_default();
    let mise_data_dir = format!("{host_home}/.local/share/mise");
    let mise_config_dir = format!("{host_home}/.config/mise");
    let output = Command::new("mise")
        .args(["exec", "apm", "--", "apm"])
        .args(args)
        .current_dir(directory)
        .env("HOME", home)
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("REQUESTS_CA_BUNDLE", bundle)
        .env("SSL_CERT_FILE", bundle)
        .env("MISE_DATA_DIR", &mise_data_dir)
        .env("MISE_GLOBAL_CONFIG_DIR", &mise_config_dir)
        // The external network is closed for the client too.
        .env("HTTP_PROXY", "http://127.0.0.1:9")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .output()
        .expect("the apm client runs");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    MiseRun {
        ok: output.status.success(),
        output: text,
    }
}

/// Enables the registries feature and configures the registry of the
/// client: the credential travels only over TLS.
fn the_client_setup(home: &Path, registry_url: &str, token: &str, bundle: &Path) {
    fs::create_dir_all(home).expect("the home of the client");
    let enabled = apm_run(
        home,
        home,
        bundle,
        &["experimental", "enable", "registries"],
    );
    assert!(
        enabled.ok || enabled.output.contains("already enabled"),
        "the registries feature is enabled: {}",
        enabled.output
    );
    let token_set = apm_run(
        home,
        home,
        bundle,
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
        bundle,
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
    child: Child,
    port: u16,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Builds the self-signed certificate of the bridge and lifts `socat` in
/// front of `behind`. Returns the bridge and the CA bundle (the system
/// CAs plus the certificate of the bridge) the client must trust.
fn the_tls_bridge(root: &Path, behind: u16) -> (Bridge, PathBuf) {
    fs::create_dir_all(root).expect("the bridge directory");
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
        "the certificate of the bridge is generated: {}",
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
    let mut bundle_bytes = fs::read(&system_bundle).expect("the system CAs");
    bundle_bytes.push(b'\n');
    bundle_bytes.extend(fs::read(&pem).expect("the certificate of the bridge"));
    let bundle = root.join("ca-bundle.pem");
    fs::write(&bundle, &bundle_bytes).expect("the CA bundle is written");

    let port = free_port();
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
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "the TLS bridge never listened");
        std::thread::sleep(Duration::from_millis(50));
    }
    (Bridge { child, port }, bundle)
}

/// The npm of the machine, without the build shim.
fn the_npm() -> Option<PathBuf> {
    let host_home = std::env::var_os("HOME")?;
    let current_path = std::env::var_os("PATH")?;
    let host_local_bin = PathBuf::from(host_home).join(".local/bin");
    std::env::split_paths(&current_path)
        .filter(|dir| dir != &host_local_bin)
        .find(|dir| dir.join("npm").is_file())
        .map(|dir| dir.join("npm"))
}

/// The tool is there, or the suite fails: a client that is absent is not
/// a green.
fn require(tool: &str) {
    assert!(
        Command::new(tool)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok(),
        "the {tool} client is not installed: this suite needs it in the PATH"
    );
}

/// A free port of the system.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("a free port")
        .local_addr()
        .expect("the address")
        .port()
}

// ---------------------------------------------------------------------------
// The catalog
// ---------------------------------------------------------------------------

/// Publishes a raw file.
fn publish_raw(file: &Path, port: u16, token: &str, path: &str, digest: Option<&str>) -> u16 {
    let mut extra: Vec<(&str, &str)> = vec![("content-type", "application/octet-stream")];
    if let Some(digest) = digest {
        extra.push(("x-checksum-sha256", digest));
    }
    let answer = Curl::call_with_headers(
        port,
        "PUT",
        &format!("/repository/{RAW_REPOSITORY}/{path}"),
        token,
        Some(file),
        &extra,
        Some(&file.with_extension("answer")),
    )
    .run();
    if answer.status != 201 {
        eprintln!(
            "the publication of {path} answered {}: {}",
            answer.status,
            String::from_utf8_lossy(&answer.body)
        );
    }
    answer.status
}

/// Publishes the skill package in the APM registry.
fn publish_apm(file: &Path, port: u16, token: &str, owner: &str, name: &str, version: &str) -> u16 {
    Curl::call_with_headers(
        port,
        "PUT",
        &format!("/apm/{APM_REPOSITORY}/v1/packages/{owner}/{name}/versions/{version}"),
        token,
        Some(file),
        &[("content-type", "application/zip")],
        Some(&file.with_extension("answer")),
    )
    .run()
    .status
}

/// Publishes the descriptor of the MCP server.
fn publish_descriptor(file: &Path, port: u16, token: &str) -> (u16, String) {
    let answer = Curl::call(
        port,
        "PUT",
        &format!("/api/v1/mcp/servers/acme%2Fweather/versions/{NPM_VERSION}"),
        token,
        Some(file),
        Some("application/json"),
        Some(&file.with_extension("answer")),
    )
    .run();
    (
        answer.status,
        String::from_utf8_lossy(&answer.body).into_owned(),
    )
}

/// Promotes a digest to the trusted channel.
fn promote(port: u16, token: &str, repository: &str, path: &str, digest: &str) -> String {
    let body = serde_json::json!({
        "repository": repository,
        "path": path,
        "digest": format!("sha256:{digest}"),
    })
    .to_string();
    let answer = Curl::call(
        port,
        "POST",
        "/api/v1/promotions",
        token,
        Some(&write_body(&body)),
        Some("application/json"),
        Some(&body_file("promotion")),
    )
    .run();
    let text = String::from_utf8_lossy(&answer.body).into_owned();
    assert_eq!(answer.status, 200, "the promotion answers: {text}");
    let document: serde_json::Value = serde_json::from_str(&text).expect("the promotion parses");
    assert_eq!(
        document["promoted"], true,
        "the promotion is granted: {text}"
    );
    text
}

/// Revokes the approval of a digest.
fn revoke(port: u16, token: &str, repository: &str, _path: &str, digest: &str) -> String {
    // The revocation names the repository and the digest: the decision
    // it withdraws is the one the promotion granted.
    let body = serde_json::json!({
        "repository": repository,
        "digest": format!("sha256:{digest}"),
        "reason": "the journey withdraws the approval",
    })
    .to_string();
    let answer = Curl::call(
        port,
        "POST",
        "/api/v1/promotions/revoke",
        token,
        Some(&write_body(&body)),
        Some("application/json"),
        Some(&body_file("revocation")),
    )
    .run();
    let text = String::from_utf8_lossy(&answer.body).into_owned();
    assert_eq!(answer.status, 200, "the revocation answers: {text}");
    let document: serde_json::Value = serde_json::from_str(&text).expect("the revocation parses");
    assert!(
        document["revoked"].as_u64().unwrap_or(0) >= 1,
        "the revocation is effective: {text}"
    );
    text
}

/// The view of the catalog about a package.
fn the_package_view_status(port: u16, token: &str, repository: &str, path: &str) -> u16 {
    Curl::call(
        port,
        "GET",
        &format!("/api/v1/packages/{repository}/{path}"),
        token,
        None,
        None,
        Some(&body_file("package-view")),
    )
    .run()
    .status
}

fn the_package_view(port: u16, token: &str, repository: &str, path: &str) -> serde_json::Value {
    let answer = Curl::call(
        port,
        "GET",
        &format!("/api/v1/packages/{repository}/{path}"),
        token,
        None,
        None,
        Some(&body_file("package-view")),
    )
    .run();
    assert_eq!(answer.status, 200, "the package view answers");
    serde_json::from_slice(&answer.body).expect("the package view parses")
}

/// The capsule of a subject: the evidence view of it.
fn the_capsule(port: u16, token: &str, subject: &str) -> serde_json::Value {
    let answer = Curl::call(
        port,
        "GET",
        &format!(
            "/api/v1/capsules?hrn={}",
            subject.replace(':', "%3A").replace('/', "%2F")
        ),
        token,
        None,
        None,
        Some(&body_file("capsule")),
    )
    .run();
    assert_eq!(answer.status, 200, "the capsule answers");
    serde_json::from_slice(&answer.body).expect("the capsule parses")
}

/// The descriptor of the MCP server, as the registry stores it.
fn the_descriptor(port: u16, token: &str) -> serde_json::Value {
    let answer = Curl::call(
        port,
        "GET",
        &format!("/v0.1/servers/acme%2Fweather/versions/{NPM_VERSION}"),
        token,
        None,
        None,
        Some(&body_file("descriptor")),
    )
    .run();
    assert_eq!(answer.status, 200, "the descriptor answers");
    let document: serde_json::Value =
        serde_json::from_slice(&answer.body).expect("the descriptor parses");
    // The contract of the registry answers the descriptor of a version
    // under the key of the server it describes.
    document["server"].clone()
}

/// The servers of the registry that name a digest: the known consumers of
/// the artifact, read from the manifests.
fn the_consumers(port: u16, token: &str, digest: &str) -> Vec<String> {
    let answer = Curl::call(
        port,
        "GET",
        "/v0.1/servers?limit=100",
        token,
        None,
        None,
        Some(&body_file("servers")),
    )
    .run();
    assert_eq!(answer.status, 200, "the servers of the registry answer");
    let document: serde_json::Value =
        serde_json::from_slice(&answer.body).expect("the servers parse");
    let servers = document["servers"].as_array().cloned().unwrap_or_default();
    let mut consumers = Vec::new();
    for entry in servers {
        let name = entry["server"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let version = entry["server"]["version"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        // The relation is observed in the manifest of the descriptor: the
        // server names the artifact and the digest of the artifact. It
        // is not a graph of executions: nothing here says that anything
        // ran.
        let packages = entry["server"]["packages"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let names = packages
            .iter()
            .any(|package| package["fileSha256"].as_str() == Some(digest));
        if !names {
            continue;
        }
        // And the version of the descriptor is consultable on its own.
        let answer = Curl::call(
            port,
            "GET",
            &format!("/v0.1/servers/acme%2Fweather/versions/{version}"),
            token,
            None,
            None,
            Some(&body_file("descriptor")),
        )
        .run();
        assert_eq!(
            answer.status, 200,
            "the descriptor of the known consumer is consultable: {name}@{version}"
        );
        consumers.push(name);
    }
    consumers.sort();
    consumers.dedup();
    consumers
}

/// The assets of the catalog that carry a digest: what the catalog still
/// knows after a revocation.
fn the_holders(port: u16, token: &str, digest: &str) -> Vec<String> {
    let answer = Curl::call(
        port,
        "GET",
        &format!("/api/v1/search?digest=sha256:{digest}"),
        token,
        None,
        None,
        Some(&body_file("search")),
    )
    .run();
    if answer.status != 200 {
        return Vec::new();
    }
    let document: serde_json::Value =
        serde_json::from_slice(&answer.body).expect("the search parses");
    let hits = document["results"].as_array().cloned().unwrap_or_default();
    hits.iter()
        .filter_map(|hit| {
            hit["asset_path"].as_str().map(|path| {
                format!(
                    "{}/{}",
                    hit["repository"].as_str().unwrap_or_default(),
                    path
                )
            })
        })
        .collect()
}

/// Reads a raw file of the trusted channel.
fn read_raw(port: u16, token: &str, path: &str) -> u16 {
    Curl::download(
        port,
        &format!("/repository/{RAW_REPOSITORY}/{path}"),
        token,
        None,
    )
    .run()
    .status
}

// ---------------------------------------------------------------------------
// The example
// ---------------------------------------------------------------------------

/// A file of the example, with the base address of the deployment in it.
fn rendered(name: &str, base: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(EXAMPLE)
        .join(name);
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("the example file {} is read: {error}", path.display()));
    text.replace(BASE_PLACEHOLDER, base)
}

/// The value a file of the example pins under a key.
///
/// The example is TOML, YAML and JSON, and the three say the value in
/// their own way: a quoted string, a bare scalar and a quoted string
/// with a comma behind it.
fn the_pin(text: &str, key: &str) -> Option<String> {
    let after = text.split(key).nth(1)?;
    let rest = after.lines().next()?.trim();
    let value = if let Some(quoted) = rest.strip_prefix('"') {
        quoted.split('"').next().unwrap_or_default()
    } else {
        rest.split(',').next().unwrap_or_default().trim()
    };
    Some(value.trim_matches('"').to_string())
}

/// The pins of a lockfile of the client: the fields that say what the
/// bytes are, and not the address they came from.
fn the_pins_of(lock: &str) -> Vec<(String, String)> {
    const KEYS: [&str; 7] = [
        "resolved_hash",
        "content_hash",
        "resolved_ref",
        "version",
        "package_type",
        "source",
        "declared_license",
    ];
    let mut pins = Vec::new();
    for line in lock.lines() {
        let trimmed = line.trim();
        for key in KEYS {
            if let Some(value) = trimmed.strip_prefix(&format!("{key}:")) {
                pins.push((key.to_string(), value.trim().to_string()));
            }
        }
        if trimmed.starts_with(".agents/skills/") && trimmed.contains(": sha256:") {
            pins.push(("deployed".to_string(), trimmed.replace(' ', "")));
        }
    }
    pins.sort();
    pins
}

// ---------------------------------------------------------------------------
// The evidence
// ---------------------------------------------------------------------------

/// The evidence of the journey: what was installed, with the digests.
///
/// The evidence is **attributable**: it carries the commit of the tree
/// that ran, the digest of every file of the example that pins
/// something, and the digest of what each client actually installed.
fn the_evidence(
    deployment: &Deployment,
    journey: &Journey,
    second: &Journey,
    release_digest: &str,
    skill_digest: &str,
    npm_digest: &str,
    skill_body_digest: &str,
) -> String {
    let mut text = String::new();
    text.push_str("HSP-381: el recorrido reproducible del stack aprobado\n");
    text.push_str("=====================================================\n\n");
    text.push_str(&format!("commit: {}\n", the_commit()));
    text.push_str(&format!(
        "deployment: {}\n",
        deployment.directory.path().display()
    ));
    text.push_str("\n-- los pins del ejemplo (sha256 del fichero) --\n");
    for file in ["mise.lock", "apm.lock.yaml", "mcp/server.json"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(EXAMPLE)
            .join(file);
        let digest = fs::read(&path)
            .map(|bytes| sha256_of(&bytes))
            .unwrap_or_else(|error| format!("unreadable: {error}"));
        text.push_str(&format!("{file}: {digest}\n"));
    }
    text.push_str("\n-- lo que el despliegue sirvió --\n");
    text.push_str(&format!("tool (mise):     {release_digest}\n"));
    text.push_str(&format!("skill (apm):     {skill_digest}\n"));
    text.push_str(&format!("skill body:      {skill_body_digest}\n"));
    text.push_str(&format!("package (npm):   {npm_digest}\n"));
    text.push_str("\n-- lo que instaló cada cliente (primera vuelta) --\n");
    text.push_str(&format!("installed tool:  {}\n", journey.tool_digest));
    text.push_str(&format!("installed skill: {}\n", journey.skill_digest));
    text.push_str(&format!("artifact (mcp):  {}\n", journey.package_digest));
    text.push_str(
        "\n-- lo que instaló cada cliente (segunda vuelta: caché limpia, red cerrada) --\n",
    );
    text.push_str(&format!("installed tool:  {}\n", second.tool_digest));
    text.push_str(&format!("installed skill: {}\n", second.skill_digest));
    text.push_str(&format!("artifact (mcp):  {}\n", second.package_digest));
    text
}

/// The commit of the tree that is running, or `desconocido`.
///
/// The evidence is attributable: without the commit, a digest does not say
/// which code produced it.
fn the_commit() -> String {
    Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|commit| !commit.is_empty())
        .unwrap_or_else(|| "desconocido".to_string())
}

/// The SHA-256 of some bytes, in hexadecimal.
fn sha256_of(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A private process-owned directory for request and response bodies.
fn scratch() -> &'static Path {
    static DIRECTORY: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    DIRECTORY
        .get_or_init(|| {
            tempfile::Builder::new()
                .prefix("hsp381-")
                .tempdir()
                .expect("private scratch directory")
        })
        .path()
}

/// A file with a body, in the temporary directory of the process.
fn write_body(body: &str) -> PathBuf {
    let path = scratch().join(format!("hsp381-body-{}", sha256_of(body.as_bytes())));
    fs::write(&path, body).expect("the body is written");
    path
}

/// The file where a body is written.
fn body_file(name: &str) -> PathBuf {
    scratch().join(format!("hsp381-{name}.json"))
}
