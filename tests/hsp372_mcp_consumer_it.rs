//! HSP-372: the consumer of the contract, for real.
//!
//! The suite of the registry measures the contract **in process**. This
//! one measures the other half of AC3: that a client which is not the
//! registry finds a server, resolves its descriptor and installs the
//! package it points at.
//!
//! What makes it a consumer and not another test of the registry:
//!
//! - the client is a **program outside the repository**
//!   ([`tests/consumer/mcp-registry-consumer.mjs`](consumer/mcp-registry-consumer.mjs)):
//!   it speaks HTTP and it uses the real `npm` client, and it does not
//!   link a single line of the Rust code of Hodei;
//! - the service is the **real binary**, started against a **real
//!   Dgraph**, with a real CAS and the real Cedar policy;
//! - the package is published with the **real `npm` client**, and the
//!   digest of the descriptor is the digest of the bytes the service
//!   serves.
//!
//! What it needs: `node`, `npm`, `curl` and a Dgraph alpha. Without the
//! alpha the suite skips itself (the convention of the `*_it` targets) and
//! the gate of the pipeline declares `NOT_RUN`; without `node` or `npm` it
//! **fails**, because a client that is absent is never a green.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

use hodei_catalog::CatalogReader;
use sha2::{Digest, Sha256};
use support::{Curl, Deployment, FIRST_ACCOUNT};

/// The repository of npm that holds the package of the consumer.
const NPM_REPOSITORY: &str = "npm-hosted";

/// The package the consumer installs.
const PACKAGE: &str = "weather-mcp";

/// The version of the package.
const VERSION: &str = "1.0.0";

/// The server of the descriptor.
const SERVER: &str = "acme/weather";

/// The consumer, in the repository.
fn the_consumer() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/consumer/mcp-registry-consumer.mjs")
}

/// The version of a tool, or why it is not available.
fn the_version_of(tool: &str) -> Option<String> {
    let output = Command::new(tool).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The tool is there, or the suite fails: a client that is absent is not
/// a green.
fn require(tool: &str) {
    assert!(
        the_version_of(tool).is_some(),
        "the {tool} client is not installed: this suite needs it in the PATH"
    );
}

/// The `npm` of the machine, without the build shim.
///
/// The shim of `<host HOME>/.local/bin` re-invokes itself when `HOME`
/// changes, and the client of this suite runs with its own `HOME`: with
/// the shim in the path the client would call itself forever.
fn the_npm() -> Option<PathBuf> {
    let host_home = std::env::var_os("HOME")?;
    let current_path = std::env::var_os("PATH")?;
    let host_local_bin = PathBuf::from(host_home).join(".local/bin");
    std::env::split_paths(&current_path)
        .filter(|dir| dir != &host_local_bin)
        .find(|dir| dir.join("npm").is_file())
        .map(|dir| dir.join("npm"))
}

/// The policy of the deployment: alice publishes, and the publication of
/// a descriptor is an administrative act.
fn the_policy() -> String {
    format!(
        r#"permit(principal == Iam::User::"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice", action == Admin::Action::"AccessAdminApi", resource);
permit(principal == Iam::User::"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice", action == Artifacts::Action::"CreateRepository", resource);
permit(principal == Iam::User::"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice", action == Artifacts::Action::"UploadAsset", resource);
permit(principal == Iam::User::"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice", action == Artifacts::Action::"DownloadAsset", resource);
"#
    )
}

/// The SHA-256 of some bytes, in hexadecimal.
fn sha256_of(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The files that a directory holds, at any depth.
fn stored_files(path: &Path) -> usize {
    std::fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| {
                    if entry.path().is_dir() {
                        stored_files(&entry.path())
                    } else {
                        1
                    }
                })
                .sum()
        })
        .unwrap_or(0)
}

/// A package of npm, ready to be published.
fn the_package(dir: &Path) {
    std::fs::create_dir_all(dir).expect("the package directory");
    std::fs::write(
        dir.join("package.json"),
        format!(
            "{{\"name\":\"{PACKAGE}\",\"version\":\"{VERSION}\",\"main\":\"index.js\",\
             \"description\":\"a package for the consumer of the MCP registry\"}}"
        ),
    )
    .expect("package.json");
    std::fs::write(dir.join("index.js"), "module.exports = 'weather 1';\n").expect("index.js");
}

/// The `.npmrc` of the client, with the credential of the deployment.
///
/// The credential goes in the file and never in the command line.
fn the_npmrc(dir: &Path, port: u16, token: &str) -> PathBuf {
    let rc = dir.join("npmrc");
    std::fs::write(
        &rc,
        format!(
            "registry=http://127.0.0.1:{port}/npm/{NPM_REPOSITORY}/\n\
             //127.0.0.1:{port}/npm/{NPM_REPOSITORY}/:_authToken={token}\n\
             fetch-retries=0\n\
             update-notifier=false\n"
        ),
    )
    .expect("the npmrc is written");
    rc
}

/// The catalog seeder.
///
/// The seeding happens in another process: the graph holds the lock of
/// its namespace and the service is another process that has to be able
/// to open it.
#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

/// The consumer of the contract discovers a server and installs its
/// package.
#[test]
fn a_real_consumer_discovers_a_server_and_installs_its_package() {
    // The alpha: without it there is nothing to measure, and the suite
    // says so instead of pretending.
    support::graph_profile::skip_unless_configured();
    require("node");
    require("npm");
    require("curl");
    let npm = the_npm().expect("the npm of the machine, without the shim");

    let deployment = Deployment::new();
    deployment.write_policy(&the_policy());
    // The schema of the deployment has to declare the administrative
    // action: the surface of the publication is administrative, and a
    // bundle that does not declare it does not boot.
    std::fs::write(
        deployment.directory.path().join("schema.json"),
        std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("config/examples/schema.json"))
            .expect("the schema of the example"),
    )
    .expect("the schema is written");
    deployment.seed_npm(&[(NPM_REPOSITORY, serde_json::Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");

    // The port is chosen before the service starts: the public address of
    // the deployment has to name it, because the descriptor of a package
    // that this deployment hosts points at it.
    let port = support::free_port();
    let mut service = deployment.start_on(
        port,
        &[
            ("HODEI_SECURITY__ADMIN_API_ENABLED", "true"),
            (
                "HODEI_PUBLIC_URL__PUBLIC_BASE_URL",
                &format!("http://127.0.0.1:{port}"),
            ),
        ],
    );

    let root = deployment.directory.path();
    std::fs::create_dir_all(root.join("home")).expect("the home of the client");

    // The package is published with the real client, first: the content
    // store has to hold bytes **before** the refusal is measured, because
    // "no byte" is what an empty store says before anything happens.
    let package_dir = root.join("package");
    the_package(&package_dir);
    let rc = the_npmrc(root, port, &token);
    let published = Command::new("timeout")
        .args([
            "120",
            npm.to_str().expect("the npm"),
            "--userconfig",
            rc.to_str().expect("the npmrc"),
            "--globalconfig",
            root.join("no-global-config")
                .to_str()
                .expect("the global config"),
            "--cache",
            root.join("cache").to_str().expect("the cache"),
            "--no-audit",
            "--no-fund",
            "--loglevel=warn",
            "--fetch-timeout=20000",
            "--fetch-retries=0",
            "publish",
            "--access",
            "public",
        ])
        .env("HOME", root.join("home"))
        .current_dir(&package_dir)
        .output()
        .expect("npm runs");
    eprintln!(
        "npm publish:\n{}{}",
        String::from_utf8_lossy(&published.stdout),
        String::from_utf8_lossy(&published.stderr)
    );
    assert!(
        published.status.success(),
        "npm publish failed:\n{}{}",
        String::from_utf8_lossy(&published.stdout),
        String::from_utf8_lossy(&published.stderr)
    );

    // A document that does not fit the closed profile leaves no trace in
    // the **real** graph and in the **real** content store: no
    // repository of the registry of the account, no asset, and no file
    // added to the store.
    //
    // The store is addressed by content, so the count of files proves that
    // no **new** content was stored and not that nothing was written. The
    // comparison is not vacuous all the same: the store holds the
    // content of the package of npm before the refusal.
    let bytes_before = stored_files(Path::new(&deployment.cas));
    assert!(
        bytes_before > 0,
        "the content store holds content: the comparison that follows is not vacuous"
    );
    let outside = root.join("outside.json");
    std::fs::write(
        &outside,
        serde_json::json!({
            "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
            "name": "acme/outside",
            "description": "MCP server acme/outside, published in this registry.",
            "version": "1.0.0",
            "remotes": [{
                "type": "streamable-http",
                "url": "https://weather.example.com/mcp",
                "headers": [{ "name": "Authorization", "value": "Bearer hunter2-secret" }]
            }]
        })
        .to_string(),
    )
    .expect("the document is written");
    let answer = Curl::call(
        port,
        "PUT",
        "/api/v1/mcp/servers/acme%2Foutside/versions/1.0.0",
        &token,
        Some(&outside),
        Some("application/json"),
        Some(&root.join("outside-answer.json")),
    )
    .run();
    assert_eq!(
        answer.status,
        422,
        "the document outside the closed profile is refused: {}",
        String::from_utf8_lossy(&answer.body)
    );

    // The graph has no row of the registry of the account.
    let tenant = deployment
        .graph
        .as_ref()
        .expect("the harness runs on the graph profile");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the runtime");
    let catalog = runtime.block_on(async { tenant.catalog_store().await });
    assert!(
        matches!(
            runtime.block_on(catalog.repository(FIRST_ACCOUNT, "mcp-registry")),
            Err(hodei_catalog::CatalogError::Missing { .. })
        ),
        "the registry of the account was not created in the graph"
    );

    // And the content store has no byte that came from the refusal.
    assert_eq!(
        stored_files(Path::new(&deployment.cas)),
        bytes_before,
        "the refused publication added no file to the content store"
    );

    // And the listing is empty: nothing of the refusal is served.
    let answer = Curl::call(
        port,
        "GET",
        "/v0.1/servers",
        &token,
        None,
        None,
        Some(&root.join("listing.json")),
    )
    .run();
    assert_eq!(answer.status, 200, "the listing answers");
    let listing: serde_json::Value =
        serde_json::from_slice(&answer.body).expect("the listing is a document");
    assert_eq!(
        listing["metadata"]["count"], 0,
        "the listing is empty: {listing}"
    );

    // The digest of the descriptor is the digest of the bytes the service
    // serves: it is read from the service and not declared by hand.
    let tarball = root.join(format!("{PACKAGE}-{VERSION}.tgz"));
    let answer = Curl::download(
        port,
        &format!("/npm/{NPM_REPOSITORY}/{PACKAGE}/-/{PACKAGE}-{VERSION}.tgz"),
        &token,
        Some(&tarball),
    )
    .run();
    assert_eq!(answer.status, 200, "the tarball is served");
    let digest = sha256_of(&std::fs::read(&tarball).expect("the tarball"));

    // The descriptor is published with the real binary and the real
    // Cedar.
    let description = "MCP server acme/weather, published in this registry.";
    assert_eq!(
        hodei_catalog::mcp::profile::the_description(SERVER),
        description,
        "the description the registry composes is the one the publication declares"
    );
    let body = root.join("descriptor.json");
    std::fs::write(
        &body,
        serde_json::json!({
            "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
            "name": SERVER,
            "description": description,
            "version": VERSION,
            "packages": [{
                "registryType": "npm",
                "registryBaseUrl": format!("http://127.0.0.1:{port}/npm/{NPM_REPOSITORY}"),
                "identifier": PACKAGE,
                "version": VERSION,
                "fileSha256": digest,
                "transport": { "type": "stdio" }
            }]
        })
        .to_string(),
    )
    .expect("the descriptor is written");
    let answer = Curl::call(
        port,
        "PUT",
        &format!("/api/v1/mcp/servers/acme%2Fweather/versions/{VERSION}"),
        &token,
        Some(&body),
        Some("application/json"),
        Some(&root.join("answer.json")),
    )
    .run();
    assert_eq!(
        answer.status,
        201,
        "the descriptor is published: {}",
        String::from_utf8_lossy(&answer.body)
    );

    // The publication stored its content, and the republication of the
    // same document does not add a file to a store that already holds it.
    // The store is addressed by content: this proves that there is no
    // second copy of the content, and not that nothing was written. What
    // proves that nothing was written is the moment of the publication,
    // that does not move.
    let bytes_after = stored_files(Path::new(&deployment.cas));
    assert!(
        bytes_after > bytes_before,
        "the publication stored the content of the descriptor: {bytes_before} -> {bytes_after}"
    );
    let answer = Curl::call(
        port,
        "PUT",
        &format!("/api/v1/mcp/servers/acme%2Fweather/versions/{VERSION}"),
        &token,
        Some(&body),
        Some("application/json"),
        Some(&root.join("answer-again.json")),
    )
    .run();
    assert_eq!(
        answer.status,
        201,
        "the republication of the same descriptor is the same publication: {}",
        String::from_utf8_lossy(&answer.body)
    );
    assert_eq!(
        stored_files(Path::new(&deployment.cas)),
        bytes_after,
        "the republication added no file to the content store that already held the content"
    );

    // And now the consumer, which is a program of its own.
    let workdir = root.join("consumer");
    std::fs::create_dir_all(&workdir).expect("the work directory");
    let mut consumer = Command::new("node");
    consumer
        .arg(the_consumer())
        .env("HODEI_BASE_URL", format!("http://127.0.0.1:{port}"))
        .env("HODEI_TOKEN", &token)
        .env("HODEI_SERVER", SERVER)
        .env("HODEI_WORKDIR", &workdir)
        .env("HODEI_NPM", &npm)
        .env("HOME", root.join("home"));
    let answer = consumer.output().expect("the consumer runs");
    let report = String::from_utf8_lossy(&answer.stdout).to_string();
    let trace = String::from_utf8_lossy(&answer.stderr).to_string();
    assert!(
        answer.status.success(),
        "the consumer failed:\n{trace}\n{report}"
    );
    eprintln!("the consumer says:\n{trace}\n{report}");
    let report: serde_json::Value = serde_json::from_str(&report)
        .unwrap_or_else(|error| panic!("the report parses: {error}\n{report}"));
    assert_eq!(report["verdict"], "PASS", "{report}");
    assert_eq!(report["server"], SERVER, "{report}");
    assert_eq!(report["digest_match"], true, "{report}");
    assert_eq!(
        report["declared_sha256"]
            .as_str()
            .expect("the declared digest"),
        digest,
        "the consumer saw the digest the descriptor declares"
    );
    assert_eq!(
        report["downloaded_sha256"]
            .as_str()
            .expect("the downloaded digest"),
        digest,
        "the bytes the service serves hash to the digest the descriptor declares"
    );
    assert_eq!(
        report["npm_install"]["installed_version"]
            .as_str()
            .expect("the version"),
        VERSION,
        "the real client installed the package the descriptor names"
    );

    support::stop(&mut service);
}
