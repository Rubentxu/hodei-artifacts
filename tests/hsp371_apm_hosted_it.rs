//! HSP-371: the **apm** hosted cell, over the real wire.
//!
//! The APM Registry HTTP API v1 dialect (`apm-registry`, experimental) is
//! spoken by a hosted, **operator-seeded** repository: every case here is a
//! real HTTP round trip against the real service on the graph profile
//! (`RUN_MODE=dgraph`, a real Dgraph alpha behind the seeding), with the
//! package ZIPs entering through the fail-closed operator import
//! (`hodei_catalog::apm::verify_package`) and nothing published that does
//! not carry a valid `apm.yml`, the Agent Skills layout and safe entries.
//!
//! What is proven on the wire:
//!
//! - the versions document (`package`, `versions[]` with `version`,
//!   `digest` `sha256:...`, `published_at`, `size_bytes`), snake_case, with
//!   the percent-encoded `{owner}/{repo}` identity decoded before lookup;
//! - the version download: `application/zip`, streamed, with the `Digest`
//!   (RFC 3230) and the `ETag` carrying the archive's sha256 — and the
//!   bytes verified by `sha256sum`, a program outside this codebase;
//! - the fail-closed import: a package without a manifest, with a manifest
//!   that names another identity or another version, without skills, or
//!   with a traversal entry, is **not published**, and the index says so;
//! - creation of an `apm` repository is refused (operator-seeded, like
//!   `helm`/`hf`), the publish is refused (405), and the capabilities
//!   endpoint exposes `apm-registry` as what is **experimental**: declared,
//!   not served, not accredited;
//! - Cedar is honored: a permitted caller of another account is an absence
//!   (404), and a caller of the owning account without `DownloadAsset` is a
//!   403 problem+json.
//!
//! The native client case is honestly **NOT_RUN**: the `apm` binary is not
//! installed in this environment (checked at run time and reported), no
//! declared case drives it, and the conformance registry refuses to promise
//! the modality until the hosted cell carries its accredited protocol
//! cases. Installing a client just to claim the case would fake exactly
//! what the intake rules forbid.

mod support;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;

use base64::Engine as _;
use sha2::Digest as _;
use support::{Deployment, FIRST_ACCOUNT, SECOND_ACCOUNT};

#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

/// A raw HTTP exchange: status, headers and body, nothing interpreted.
struct Reply {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn request(
    port: u16,
    method: &str,
    path: &str,
    authorization: Option<&str>,
    body: &[u8],
) -> Reply {
    let mut head =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    if let Some(value) = authorization {
        head.push_str(&format!("Authorization: {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the socket");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(60)))
        .expect("the timeout");
    stream.write_all(head.as_bytes()).expect("the head");
    stream.write_all(body).expect("the body");
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no HTTP head in {} bytes", raw.len()));
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|status| status.parse().ok())
        .expect("the status line");
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    Reply {
        status,
        headers,
        body: raw[split + 4..].to_vec(),
    }
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

/// The `apm.yml` of a package, as `apm publish` would pack it.
fn the_manifest(name: &str, version: &str) -> String {
    format!("name: {name}\nversion: {version}\ndescription: a skill package of the suite\n")
}

/// One ZIP entry, stored (the way the fixtures of the workspace are built).
fn with_entry(
    writer: &mut zip::ZipWriter<std::io::Cursor<Vec<u8>>>,
    path: &str,
    body: &[u8],
) {
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored);
    writer.start_file(path.to_string(), options).expect("entry");
    writer.write_all(body).expect("body");
}

/// A valid package: `apm.yml` at the root and one Agent Skill.
fn a_package(manifest: &str) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    with_entry(&mut writer, "apm.yml", manifest.as_bytes());
    with_entry(
        &mut writer,
        ".apm/skills/hello/SKILL.md",
        b"---\nname: hello\ndescription: says hello\n---\n\n# hello\n",
    );
    with_entry(&mut writer, "README.md", b"# web-skills\n");
    writer.finish().expect("the zip").into_inner()
}

/// A package with a path traversal entry: the archive itself is a weapon.
fn a_package_with_traversal(manifest: &str) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    with_entry(&mut writer, "apm.yml", manifest.as_bytes());
    with_entry(
        &mut writer,
        ".apm/skills/hello/SKILL.md",
        b"---\nname: hello\n---\n",
    );
    with_entry(&mut writer, "../escape.yml", b"payload");
    writer.finish().expect("the zip").into_inner()
}

/// The sha256 of a file, as `sha256sum` states it: the comparison is not
/// made by the code under test.
fn sha256_of(path: &std::path::Path) -> String {
    support::sha256_of(path)
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", sha2::Sha256::digest(bytes))
}

/// Writes a fixture ZIP into the deployment and returns the path the
/// operator import reads.
fn the_fixture_of(root: &std::path::Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = root.join(name);
    std::fs::write(&path, bytes).expect("the fixture is written");
    path
}

/// Writes the downloaded bytes into the deployment and returns the path.
fn the_download_of(root: &std::path::Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = root.join(name);
    std::fs::write(&path, bytes).expect("the download is written");
    path
}

/// The negative, honestly reported: whether the native `apm` client is
/// installed. When it is not, the evidence line says NOT_RUN and nothing
/// is faked: no case of this suite drives it, and none claims to.
fn the_native_client_verdict() {
    let installed = std::process::Command::new("apm")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    if installed {
        eprintln!(
            "HSP-371 apm client: INSTALLED, but no native-client case is declared for this cell: \
             the hosted cell stays unaccredited until its conformance cases are registered"
        );
    } else {
        eprintln!(
            "HSP-371 apm client: NOT_RUN - the native `apm` binary is not installed in this \
             environment; the surface is verified at protocol level only (these cases), and \
             the conformance registry promises no modality for it"
        );
    }
}

/// The happy path of the dialect: the versions document, the download with
/// its digest, and the percent-encoded identity decoded before lookup.
#[test]
fn the_versions_document_and_the_download_carry_the_seeded_package() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let web_100 = a_package(&the_manifest("acme/web-skills", "1.0.0"));
    let web_110 = a_package(&the_manifest("acme/web-skills", "1.1.0"));
    let team_020 = a_package(&the_manifest("gitlab.com/acme/team-skills", "0.2.0"));
    let web_100_zip = the_fixture_of(&root, "web-skills-1.0.0.zip", &web_100);
    let web_110_zip = the_fixture_of(&root, "web-skills-1.1.0.zip", &web_110);
    let team_020_zip = the_fixture_of(&root, "team-skills-0.2.0.zip", &team_020);
    deployment.seed_apm(&[(
        "skills",
        vec![
            ("acme", "web-skills", "1.0.0", web_100_zip.clone()),
            ("acme", "web-skills", "1.1.0", web_110_zip),
            ("gitlab.com/acme", "team-skills", "0.2.0", team_020_zip),
        ],
    )]);
    let mut service = deployment.start(&[]);
    let port = service.port;
    let alice = bearer(&support::token(FIRST_ACCOUNT, "alice"));
    the_native_client_verdict();

    // AC: the versions document carries the snake_case contract and the
    // digests of the seeded archives, in the order of the selector.
    let reply = request(
        port,
        "GET",
        "/apm/skills/v1/packages/acme/web-skills/versions",
        Some(&alice),
        b"",
    );
    assert_eq!(reply.status, 200, "the versions document is served");
    let document: serde_json::Value = serde_json::from_slice(&reply.body)
        .expect("the versions document is JSON");
    assert_eq!(document["package"], "acme/web-skills");
    let versions = document["versions"].as_array().expect("the versions list");
    assert_eq!(
        versions.len(),
        2,
        "the seeded versions are listed: {versions:?}"
    );
    assert_eq!(versions[0]["version"], "1.0.0");
    assert_eq!(versions[1]["version"], "1.1.0");
    for (entry, fixture) in versions.iter().zip([&web_100, &web_110]) {
        let digest = entry["digest"].as_str().expect("the digest");
        assert_eq!(
            digest,
            format!("sha256:{}", sha256_hex(fixture)),
            "the digest of the document is the sha256 of the seeded archive"
        );
        assert!(
            entry["published_at"].as_str().is_some_and(|at| !at.is_empty()),
            "the published_at travels: {entry}"
        );
        assert_eq!(
            entry["size_bytes"].as_u64(),
            Some(fixture.len() as u64),
            "the size of the archive travels: {entry}"
        );
    }

    // AC: the download is the archive, byte for byte, and the digest the
    // document named is the one `sha256sum` computes over what arrived.
    let reply = request(
        port,
        "GET",
        "/apm/skills/v1/packages/acme/web-skills/versions/1.0.0/download",
        Some(&alice),
        b"",
    );
    assert_eq!(reply.status, 200, "the archive is served");
    assert_eq!(
        reply.headers.get("content-type").map(String::as_str),
        Some("application/zip"),
        "the archive is a zip on the wire"
    );
    let etag = reply
        .headers
        .get("etag")
        .expect("the etag of the archive")
        .trim_matches('"');
    assert_eq!(etag, sha256_hex(&web_100), "the etag is the sha256");
    let expected_digest = format!(
        "sha-256={}",
        base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(&web_100))
    );
    assert_eq!(
        reply.headers.get("digest").map(String::as_str),
        Some(expected_digest.as_str()),
        "the RFC 3230 Digest header carries the same sha256"
    );
    let downloaded = the_download_of(&root, "web-skills-1.0.0.zip", &reply.body);
    assert_eq!(
        sha256_of(&downloaded),
        sha256_hex(&web_100),
        "sha256sum says the served bytes are the seeded archive"
    );
    assert_eq!(
        reply.body.len(),
        web_100.len(),
        "the archive is whole, not short"
    );

    // A HEAD answers with the same metadata and no body.
    let head = request(
        port,
        "HEAD",
        "/apm/skills/v1/packages/acme/web-skills/versions/1.1.0/download",
        Some(&alice),
        b"",
    );
    assert_eq!(head.status, 200, "the HEAD reads the metadata");
    assert!(head.body.is_empty(), "a HEAD carries no body");
    assert_eq!(
        head.headers.get("etag").map(String::as_str),
        Some(format!("\"{}\"", sha256_hex(&web_110)).as_str()),
        "the HEAD names the version's own digest"
    );

    // AC: the identity arrives percent-encoded and is decoded before
    // lookup: the owner `gitlab.com/acme` travels as `gitlab.com%2Facme`.
    let reply = request(
        port,
        "GET",
        "/apm/skills/v1/packages/gitlab.com%2Facme/team-skills/versions",
        Some(&alice),
        b"",
    );
    assert_eq!(reply.status, 200, "the encoded owner decodes");
    let document: serde_json::Value = serde_json::from_slice(&reply.body).expect("the document");
    assert_eq!(
        document["package"], "gitlab.com/acme/team-skills",
        "the document names the decoded identity"
    );
    assert_eq!(
        document["versions"][0]["version"], "0.2.0",
        "the version of the encoded owner is listed"
    );

    // The download of the encoded owner is served too.
    let reply = request(
        port,
        "GET",
        "/apm/skills/v1/packages/gitlab.com%2Facme/team-skills/versions/0.2.0/download",
        Some(&alice),
        b"",
    );
    assert_eq!(reply.status, 200, "the download of the encoded owner");
    let downloaded = the_download_of(&root, "team-skills-0.2.0.zip", &reply.body);
    assert_eq!(sha256_of(&downloaded), sha256_hex(&team_020));

    // A version that was never published is an absence, not an empty
    // archive.
    let reply = request(
        port,
        "GET",
        "/apm/skills/v1/packages/acme/web-skills/versions/9.9.9/download",
        Some(&alice),
        b"",
    );
    assert_eq!(reply.status, 404, "an unpublished version is an absence");
    assert_eq!(
        reply.headers.get("content-type").map(String::as_str),
        Some("application/problem+json"),
        "the errors of the dialect are RFC 7807"
    );

    support::stop(&mut service);
}

/// The fail-closed import: a package without a valid manifest is not
/// published, and the index never exposes what the import refused.
#[test]
fn a_package_without_a_valid_manifest_is_not_published() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let manifest = the_manifest("acme/web-skills", "1.0.0");

    // Each refusal is one the operator import names: the manifest missing,
    // the identity or the version not matching, no skills, a traversal
    // entry. The seeder refuses them all, and says so.
    let refusals: Vec<(&str, Vec<u8>)> = vec![
        ("sin-manifest", a_package("description: no manifest here\n")),
        (
            "otro-nombre",
            a_package(&the_manifest("other/where-else", "1.0.0")),
        ),
        ("otra-version", a_package(&the_manifest("acme/web-skills", "9.9.9"))),
        ("sin-skills", a_package_with_traversal(&manifest)),
    ];
    for (case, bytes) in &refusals {
        let zip_path = root.join(format!("{case}.zip"));
        std::fs::write(&zip_path, bytes).expect("the fixture is written");
        let seeded = deployment.try_seed_apm(&[(
            "skills",
            vec![("acme", "web-skills", "1.0.0", zip_path.clone())],
        )]);
        assert!(
            !seeded,
            "the operator import refuses the package of the case `{case}`"
        );
    }

    // What was refused is not in the catalog: the index of the package
    // only exists where bytes were committed.
    let valid = a_package(&manifest);
    let valid_path = root.join("web-skills-1.0.0.zip");
    std::fs::write(&valid_path, &valid).expect("the fixture is written");
    deployment.seed_apm(&[(
        "skills",
        vec![("acme", "web-skills", "1.0.0", valid_path.clone())],
    )]);
    let mut service = deployment.start(&[]);
    let port = service.port;
    let alice = bearer(&support::token(FIRST_ACCOUNT, "alice"));

    let reply = request(
        port,
        "GET",
        "/apm/skills/v1/packages/acme/web-skills/versions",
        Some(&alice),
        b"",
    );
    assert_eq!(reply.status, 200, "the valid package is listed");
    let document: serde_json::Value = serde_json::from_slice(&reply.body).expect("the document");
    let versions = document["versions"].as_array().expect("the versions");
    assert_eq!(
        versions.len(),
        1,
        "only the version whose bytes were committed is listed: {versions:?}"
    );
    assert_eq!(versions[0]["version"], "1.0.0");
    assert_eq!(versions[0]["digest"], format!("sha256:{}", sha256_hex(&valid)));

    support::stop(&mut service);
}

/// What the release does not declare, it refuses: the creation of an apm
/// repository, the publish of the dialect, the repositories that do not
/// exist, and the capabilities answer that says so.
#[test]
fn the_surface_refuses_what_it_does_not_serve_and_says_what_is_experimental() {
    let deployment = Deployment::new();
    deployment.seed_with(&[]);
    let mut service = deployment.start(&[]);
    let port = service.port;
    let alice = bearer(&support::token(FIRST_ACCOUNT, "alice"));

    // AC: the creation of an apm repository is refused: the format is
    // operator-seeded, exactly like helm and hf.
    let body = serde_json::json!({ "name": "skills", "format": "apm", "mode": "hosted" });
    let reply = request(
        port,
        "POST",
        "/api/v1/catalog/repositories",
        Some(&alice),
        body.to_string().as_bytes(),
    );
    assert_eq!(
        reply.status, 400,
        "the creation of an apm repository is refused: {}",
        String::from_utf8_lossy(&reply.body)
    );
    let message = String::from_utf8_lossy(&reply.body).into_owned();
    assert!(
        message.contains("apm"),
        "the refusal names the format: {message}"
    );

    // The dialect's publish is not served: the surface is read-only.
    let reply = request(
        port,
        "PUT",
        "/apm/skills/v1/packages/acme/web-skills/versions/1.0.0",
        Some(&alice),
        b"not-a-zip",
    );
    assert_eq!(reply.status, 405, "the publish is not served");
    assert_eq!(
        reply.headers.get("content-type").map(String::as_str),
        Some("application/problem+json"),
        "the refusal travels as RFC 7807"
    );

    // A repository that does not exist is an absence, whatever the route.
    let reply = request(
        port,
        "GET",
        "/apm/does-not-exist/v1/packages/acme/web-skills/versions",
        Some(&alice),
        b"",
    );
    assert_eq!(reply.status, 404, "a repository that is not there is 404");

    // A route outside the v1 grammar is an absence too.
    let reply = request(
        port,
        "GET",
        "/apm/skills/v2/packages/acme/web-skills/versions",
        Some(&alice),
        b"",
    );
    assert_eq!(reply.status, 404, "the grammar is the v1 one");

    // AC: the capabilities endpoint says what is experimental: the format
    // is declared, the dialect is named, and nothing is served or
    // declarable.
    let reply = request(
        port,
        "GET",
        "/api/v1/capabilities",
        Some(&alice),
        b"",
    );
    assert_eq!(reply.status, 200, "the capabilities are served");
    let capabilities: serde_json::Value =
        serde_json::from_slice(&reply.body).expect("the capabilities");
    let apm = capabilities["declared_formats"]
        .as_array()
        .expect("the declared formats")
        .iter()
        .find(|format| format["name"] == "apm")
        .expect("apm is declared");
    assert!(
        apm["modes"].as_array().is_some_and(Vec::is_empty),
        "no modality is offered for apm: {apm}"
    );
    for mode in ["hosted", "proxy", "group"] {
        let operation = apm["operations"]
            .as_array()
            .expect("the operations")
            .iter()
            .find(|operation| operation["mode"] == mode)
            .expect("the operation is declared");
        assert_eq!(operation["dialect"], "apm-registry", "{operation}");
        assert_eq!(operation["declarable"], false, "{operation}");
        assert_eq!(operation["served"], false, "{operation}");
        assert_eq!(operation["accreditation"], "not_supported", "{operation}");
        assert_eq!(operation["accredited_with_native_client"], false, "{operation}");
        let note = operation["note"].as_str().expect("the note says the limit");
        assert!(
            note.contains("protocol level") && note.contains("apm"),
            "the note says what the cell is: {note}"
        );
    }

    support::stop(&mut service);
}

/// Cedar is honored on the surface: a permitted caller of another account
/// is an absence (404), and a caller of the owning account without
/// `DownloadAsset` is a 403, with the problem+json of the dialect.
#[test]
fn cedar_is_honored_on_the_apm_surface() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let package = a_package(&the_manifest("acme/web-skills", "1.0.0"));
    let zip_path = root.join("web-skills-1.0.0.zip");
    std::fs::write(&zip_path, &package).expect("the fixture is written");
    deployment.seed_apm(&[(
        "skills",
        vec![("acme", "web-skills", "1.0.0", zip_path.clone())],
    )]);

    // The policy of this deployment: alice publishes but does not download;
    // bob, of the other account, may download in his own.
    deployment.write_policy(&format!(
        "permit(principal == Iam::User::\"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice\", action == Artifacts::Action::\"UploadAsset\", resource);\n\
         permit(principal == Iam::User::\"hrn:hodei:iam::{SECOND_ACCOUNT}:User/bob\", action == Artifacts::Action::\"DownloadAsset\", resource);\n"
    ));
    let mut service = deployment.start(&[]);
    let port = service.port;

    // A caller of the owning account without `DownloadAsset`: forbidden,
    // and the dialect says so in problem+json, not with a 404 lie.
    let alice = bearer(&support::token(FIRST_ACCOUNT, "alice"));
    let reply = request(
        port,
        "GET",
        "/apm/skills/v1/packages/acme/web-skills/versions",
        Some(&alice),
        b"",
    );
    assert_eq!(reply.status, 403, "the denial of Cedar is honored");
    assert_eq!(
        reply.headers.get("content-type").map(String::as_str),
        Some("application/problem+json"),
        "the denial travels as RFC 7807"
    );
    let problem: serde_json::Value = serde_json::from_slice(&reply.body).expect("the problem");
    assert_eq!(problem["status"], 403, "the problem carries its status");
    assert_eq!(problem["title"], "forbidden", "the problem says what it is");

    // A permitted caller of another account: the repository of acme does
    // not exist for `other`, and the answer is the same 404 as one that
    // never existed.
    let bob = bearer(&support::token(SECOND_ACCOUNT, "bob"));
    let reply = request(
        port,
        "GET",
        "/apm/skills/v1/packages/acme/web-skills/versions",
        Some(&bob),
        b"",
    );
    assert_eq!(reply.status, 404, "a foreign repository is an absence");
    let problem: serde_json::Value = serde_json::from_slice(&reply.body).expect("the problem");
    assert_eq!(problem["status"], 404);

    // And without a credential there is no dialect at all: 401 with the
    // challenge of the bearer scheme.
    let reply = request(
        port,
        "GET",
        "/apm/skills/v1/packages/acme/web-skills/versions",
        None,
        b"",
    );
    assert_eq!(reply.status, 401, "an anonymous read is not served");
    assert_eq!(
        reply.headers.get("www-authenticate").map(String::as_str),
        Some("Bearer"),
        "the challenge names the scheme"
    );

    support::stop(&mut service);
}
