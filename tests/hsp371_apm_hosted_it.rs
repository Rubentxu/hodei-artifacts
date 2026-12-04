//! HSP-371: the **apm** hosted cell, over the real wire and with the real
//! client.
//!
//! The APM Registry HTTP API v1 dialect (`apm-registry`, experimental) is
//! spoken by a **hosted** repository. Two observation sources, one cell:
//!
//! **Protocol level** — real HTTP round trips against the real service on
//! the graph profile (`RUN_MODE=dgraph`, a real Dgraph alpha behind the
//! seeding): the versions document (`package`, `versions[]` with
//! `version`, `digest` `sha256:...`, `published_at`, `size_bytes`),
//! snake_case, with the percent-encoded `{owner}/{repo}` identity decoded
//! before lookup; the streamed download with the `Digest` (RFC 3230) and
//! the `ETag`, bytes verified by `sha256sum`, a program outside this
//! codebase; the fail-closed publish (a package without a manifest, with a
//! manifest that names another identity or another version, without
//! skills, or with a traversal entry, is a `422` and nothing is
//! published); immutability (`409` on a second publication of the same
//! version with other bytes); Cedar (denial is `403` problem+json, a
//! permitted caller of another account is an absence `404`).
//!
//! **The native client** — the real `apm` CLI (0.39.2, pinned via mise,
//! the workspace's tool manager): `apm publish` of a project with
//! `apm.yml` and `.apm/skills/`, `apm install` from the registry,
//! `apm.lock.yaml` reproducible under `--frozen`, and the client's own
//! errors when the registry refuses. The client never sends credentials
//! over plain HTTP, so the authenticated cases run over an ephemeral TLS
//! bridge (`socat OPENSSL-LISTEN` in front of the service, the same shape
//! the go.sum suite uses), with the client's CA bundle carrying the
//! bridge certificate.
//!
//! The capabilities endpoint exposes `apm-registry` with the hosted, the
//! proxy (HSP-379) and the group (HSP-382) modalities served and
//! accredited **with the native client**.

mod support;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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

fn request(port: u16, method: &str, path: &str, authorization: Option<&str>, body: &[u8]) -> Reply {
    request_with_headers(port, method, path, authorization, &[], body)
}

fn request_with_content_type(
    port: u16,
    method: &str,
    path: &str,
    authorization: Option<&str>,
    content_type: &str,
    body: &[u8],
) -> Reply {
    request_with_headers(
        port,
        method,
        path,
        authorization,
        &[("Content-Type", content_type)],
        body,
    )
}

fn request_with_headers(
    port: u16,
    method: &str,
    path: &str,
    authorization: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> Reply {
    let mut head =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    if let Some(value) = authorization {
        head.push_str(&format!("Authorization: {value}\r\n"));
    }
    let mut has_content_length = false;
    for (name, value) in extra_headers {
        if name.eq_ignore_ascii_case("content-length") {
            has_content_length = true;
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if !has_content_length {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the socket");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(60)))
        .expect("the timeout");
    stream.write_all(head.as_bytes()).expect("the head");
    if !body.is_empty() {
        let _ = stream.write_all(body);
    }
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
fn with_entry(writer: &mut zip::ZipWriter<std::io::Cursor<Vec<u8>>>, path: &str, body: &[u8]) {
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    writer.start_file(path.to_string(), options).expect("entry");
    writer.write_all(body).expect("body");
}

/// Valid SKILL.md frontmatter satisfying the B4 contract.
const VALID_SKILL_DOC: &[u8] = b"---\nname: hello\ndescription: says hello\n---\n\n# hello\n";

/// A valid package: `apm.yml` at the root and one Agent Skill.
fn a_package(manifest: &str) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    with_entry(&mut writer, "apm.yml", manifest.as_bytes());
    with_entry(&mut writer, ".apm/skills/hello/SKILL.md", VALID_SKILL_DOC);
    with_entry(&mut writer, "README.md", b"# web-skills\n");
    writer.finish().expect("the zip").into_inner()
}

/// A valid package built with standard trailing-slash directory entries
/// (the way `zip -r` produces archives, M5).
fn a_package_with_directories(manifest: &str) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    writer
        .add_directory(".apm/".to_string(), options)
        .expect("dir");
    writer
        .add_directory(".apm/skills/".to_string(), options)
        .expect("dir");
    writer
        .add_directory(".apm/skills/hello/".to_string(), options)
        .expect("dir");
    with_entry(&mut writer, "apm.yml", manifest.as_bytes());
    with_entry(&mut writer, ".apm/skills/hello/SKILL.md", VALID_SKILL_DOC);
    with_entry(&mut writer, "README.md", b"# web-skills with dirs\n");
    writer.finish().expect("the zip").into_inner()
}

/// A genuine package with a valid manifest and README, but NO Agent Skills
/// under `.apm/skills/` (M3).
fn a_package_without_skills(manifest: &str) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    with_entry(&mut writer, "apm.yml", manifest.as_bytes());
    with_entry(&mut writer, "README.md", b"# no skills here\n");
    writer.finish().expect("the zip").into_inner()
}

/// A package with a valid manifest and a custom `SKILL.md` body (for B4
/// contract tests: empty, garbage, missing frontmatter).
fn a_package_with_skill(manifest: &str, skill_body: &[u8]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    with_entry(&mut writer, "apm.yml", manifest.as_bytes());
    with_entry(&mut writer, ".apm/skills/hello/SKILL.md", skill_body);
    writer.finish().expect("the zip").into_inner()
}

/// A package with a valid manifest and valid `SKILL.md`, plus a path
/// traversal entry so rejection is guaranteed to be caused by traversal.
fn a_package_with_traversal(manifest: &str) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    with_entry(&mut writer, "apm.yml", manifest.as_bytes());
    with_entry(&mut writer, ".apm/skills/hello/SKILL.md", VALID_SKILL_DOC);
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
    let document: serde_json::Value =
        serde_json::from_slice(&reply.body).expect("the versions document is JSON");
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
            entry["published_at"]
                .as_str()
                .is_some_and(|at| !at.is_empty()),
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
    // the identity or the version not matching, genuinely no skills, a
    // traversal entry, and empty/garbage SKILL.md documents (B4). The
    // seeder refuses them all, and says so.
    let refusals: Vec<(&str, Vec<u8>)> = vec![
        ("sin-manifest", a_package("description: no manifest here\n")),
        (
            "otro-nombre",
            a_package(&the_manifest("other/where-else", "1.0.0")),
        ),
        (
            "otra-version",
            a_package(&the_manifest("acme/web-skills", "9.9.9")),
        ),
        ("sin-skills", a_package_without_skills(&manifest)),
        ("traversal", a_package_with_traversal(&manifest)),
        ("skill-vacio", a_package_with_skill(&manifest, b"")),
        (
            "skill-basura",
            a_package_with_skill(&manifest, b"\x00\x01\x02 binary garbage"),
        ),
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
    assert_eq!(
        versions[0]["digest"],
        format!("sha256:{}", sha256_hex(&valid))
    );

    support::stop(&mut service);
}

/// What the release does not declare, it refuses: the routes outside the
/// v1 grammar, the publish on a route that is not the publish route, and
/// the capabilities answer that says exactly what is declared, served and
/// accredited.
#[test]
fn the_surface_refuses_what_it_does_not_serve_and_says_what_is_accredited() {
    let deployment = Deployment::new();
    deployment.seed_with(&[]);
    let mut service = deployment.start(&[]);
    let port = service.port;
    let alice = bearer(&support::token(FIRST_ACCOUNT, "alice"));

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

    // A publish on a route that is not the publish route is a 405.
    let reply = request(
        port,
        "PUT",
        "/apm/skills/v1/packages/acme/web-skills/versions/1.0.0/download",
        Some(&alice),
        b"not-a-zip",
    );
    assert_eq!(reply.status, 405, "only the publish route accepts PUT");
    assert_eq!(
        reply.headers.get("content-type").map(String::as_str),
        Some("application/problem+json"),
        "the refusal travels as RFC 7807"
    );

    // AC: the capabilities endpoint says exactly what the cell is: the
    // hosted, the proxy and the group modalities are declarable, served
    // and accredited with the native client (the proxy since HSP-379 and
    // the group since HSP-382).
    let reply = request(port, "GET", "/api/v1/capabilities", Some(&alice), b"");
    assert_eq!(reply.status, 200, "the capabilities are served");
    let capabilities: serde_json::Value =
        serde_json::from_slice(&reply.body).expect("the capabilities");
    let apm = capabilities["declared_formats"]
        .as_array()
        .expect("the declared formats")
        .iter()
        .find(|format| format["name"] == "apm")
        .expect("apm is declared");
    assert_eq!(
        apm["experimental"], true,
        "apm format is explicitly marked experimental on /api/v1/capabilities: {apm}"
    );
    let modes: Vec<&str> = apm["modes"]
        .as_array()
        .expect("the modes")
        .iter()
        .filter_map(|mode| mode.as_str())
        .collect();
    assert_eq!(
        modes,
        vec!["hosted", "proxy", "group"],
        "the hosted, the proxy and the group modalities are offered: {apm}"
    );
    for mode in ["hosted", "proxy", "group"] {
        let operation = apm["operations"]
            .as_array()
            .expect("the operations")
            .iter()
            .find(|operation| operation["mode"] == mode)
            .expect("the operation is declared");
        assert_eq!(operation["dialect"], "apm-registry", "{operation}");
        assert_eq!(
            operation["experimental"], true,
            "every apm operation is marked experimental: {operation}"
        );
        assert_eq!(operation["declarable"], true, "{operation}");
        assert_eq!(operation["served"], true, "{operation}");
        assert_eq!(operation["accreditation"], "native_client", "{operation}");
        assert_eq!(
            operation["accredited_with_native_client"], true,
            "{operation}"
        );
        let note = operation["note"].as_str().expect("the experimental note");
        assert!(
            note.contains("experimental"),
            "the {mode} note states the experimental status: {note}"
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

// ---------------------------------------------------------------------------
// The native client (`apm` 0.39.2, pinned via mise) over an ephemeral TLS
// bridge: publish, install, lockfile, and the client's own errors.
// ---------------------------------------------------------------------------

/// The pinned version of the client, as the intake fixes it.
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

    /// Asserts failure, without assuming the client's phrasing.
    fn expect_any_failure(self, what: &str) -> String {
        assert!(
            !self.ok,
            "{what} must fail (the registry refuses it), but the client succeeded:\n{}",
            self.output
        );
        self.output
    }
}

/// One `apm` command through mise, in `directory`, with the isolated
/// environment of its own `HOME` and cache and the CA bundle of the
/// bridge in its trust store.
fn apm_run(home: &std::path::Path, directory: &std::path::Path, args: &[&str]) -> ClientRun {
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
fn the_client_setup(home: &std::path::Path, registry_url: &str, token: &str) {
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
fn the_tls_bridge(root: &std::path::Path, behind: u16) -> (Bridge, PathBuf) {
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

/// A free port of the system.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("a free port")
        .local_addr()
        .expect("the address")
        .port()
}

/// The publisher's project: `apm.yml` naming the identity, the skill, and
/// the `registries:` block pointing at the bridge. The `acme/` directory
/// exists because the client packs `{owner}/{name}-{version}.zip` in place.
fn the_publisher_project(root: &std::path::Path, registry_url: &str, skill_body: &str) -> PathBuf {
    let project = root.join("publisher");
    let package_dir = project.join("acme");
    std::fs::create_dir_all(&package_dir).expect("the identity directory of the pack");
    std::fs::create_dir_all(project.join(".apm/skills/hello")).expect("the skill layout");
    std::fs::write(
        project.join("apm.yml"),
        format!(
            "name: acme/web-skills\nversion: 1.0.0\ndescription: a real skill package\nlicense: MIT\n\nregistries:\n  corp-main:\n    url: {registry_url}\n"
        ),
    )
    .expect("the manifest is written");
    std::fs::write(project.join(".apm/skills/hello/SKILL.md"), skill_body)
        .expect("the skill is written");
    project
}

/// The consumer's project: a registry dependency of the published package.
fn the_consumer_project(root: &std::path::Path, registry_url: &str, version: &str) -> PathBuf {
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

/// The digest the publish echoed, read from the client's own output.
fn the_published_digest(output: &str) -> String {
    output
        .lines()
        .find_map(|line| {
            let (label, value) = line.split_once(':')?;
            label.trim().eq("digest").then(|| {
                // The client echoes the digest with its `sha256:` prefix;
                // the hex is what the lockfile pins after that prefix.
                value
                    .trim()
                    .strip_prefix("sha256:")
                    .unwrap_or(value.trim())
                    .to_string()
            })
        })
        .expect("the publish echoes its digest")
}

/// The `resolved_hash` of the first dependency of the lockfile.
fn the_locked_hash(project: &std::path::Path) -> String {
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

/// AC#1 with the real client, pinned (`apm` 0.39.2 via mise): `apm
/// publish` of a project with `apm.yml` and `.apm/skills/`, `apm install`
/// from the registry, and the lockfile reproducible under `--frozen`. The
/// authenticated publish and the authenticated install travel over an
/// ephemeral TLS bridge, because the client never sends credentials over
/// plain HTTP. The digest is proven three ways: the publish echoes it,
/// the lockfile records it as `resolved_hash`, and `sha256sum` — outside
/// this codebase — confirms the installed skill's bytes.
#[test]
fn the_real_apm_client_publishes_installs_and_reproduces_the_lockfile() {
    the_client_tools_or_panic();
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    // The hosted apm repository exists empty: the client publishes into it.
    deployment.seed_apm(&[("skills", vec![])]);
    let mut service = deployment.start(&[]);
    let (bridge, bundle) = the_tls_bridge(&root.join("bridge"), service.port);
    // The registry URL carries the repository prefix: the client appends
    // `/v1/packages/...` to exactly this base, and the credential
    // attaches only when the configured URL matches the destination.
    let registry_url = format!("https://127.0.0.1:{}/apm/skills", bridge.port);

    // The publisher's client: alice's token, attached to the registry URL.
    let publisher_home = root.join("publisher-home");
    std::fs::create_dir_all(&publisher_home).expect("the client home");
    std::fs::copy(&bundle, publisher_home.join("ca-bundle.pem"))
        .expect("the bundle of the publisher");
    the_client_setup(
        &publisher_home,
        &registry_url,
        &support::token(FIRST_ACCOUNT, "alice"),
    );
    let skill_body = "---\nname: hello\ndescription: says hello\n---\n\n# hello\n";
    let project = the_publisher_project(&root, &registry_url, skill_body);

    // AC: the real publish. The client packs `apm.yml` + `.apm/` and PUTs
    // the archive with the bearer credential.
    let published = apm_run(
        &publisher_home,
        &project,
        &[
            "-v",
            "publish",
            "--package",
            "acme/web-skills",
            "--registry",
            "corp-main",
        ],
    )
    .expect("the real apm publish succeeds");
    let digest = the_published_digest(&published);

    // AC: the real install, authenticated, from the registry.
    let consumer_home = root.join("consumer-home");
    std::fs::create_dir_all(&consumer_home).expect("the client home");
    std::fs::copy(&bundle, consumer_home.join("ca-bundle.pem"))
        .expect("the bundle of the consumer");
    the_client_setup(
        &consumer_home,
        &registry_url,
        &support::token(FIRST_ACCOUNT, "alice"),
    );
    let consumer = the_consumer_project(&root, &registry_url, "1.0.0");
    let installed = apm_run(
        &consumer_home,
        &consumer,
        &["-v", "install", "--target", "agent-skills"],
    )
    .expect("the real apm install succeeds");
    assert!(
        installed.contains("Installed 1 APM dependency"),
        "the install reports the dependency: {installed}"
    );

    // What is installed is what was published: the deployed skill is the
    // file the publisher wrote, byte for byte, and `sha256sum` — outside
    // this codebase — says so.
    let installed_skill = consumer.join(".agents/skills/hello/SKILL.md");
    assert!(
        installed_skill.is_file(),
        "the skill is deployed: {installed}"
    );
    assert_eq!(
        support::sha256_of(&installed_skill),
        format!("{:x}", sha2::Sha256::digest(skill_body)),
        "the deployed skill is byte for byte the published one"
    );

    // The lockfile's trust anchor is the archive's sha256: the publish
    // echoed it and the lockfile recorded it as `resolved_hash`. Two
    // independent answers of the registry, one value.
    let locked = the_locked_hash(&consumer);
    assert!(
        locked.ends_with(&digest),
        "the lockfile pins the digest the publish echoed: {locked} vs {digest}"
    );

    // AC: the lockfile is reproducible. A frozen second install verifies
    // the deployed files against the hashes it records: nothing moves.
    let frozen = apm_run(
        &consumer_home,
        &consumer,
        &["install", "--target", "agent-skills", "--frozen"],
    )
    .expect("the frozen install succeeds");
    assert!(
        frozen.contains("already up to date"),
        "the frozen install reports no changes: {frozen}"
    );
    assert!(
        frozen.contains("Deployed files verified against apm.lock.yaml"),
        "the frozen install verified the deployed files: {frozen}"
    );

    // The versions document the client resolved against is served on the
    // plain wire too, with the same digest: the surface and the client
    // speak of the same archive.
    let alice = bearer(&support::token(FIRST_ACCOUNT, "alice"));
    let reply = request(
        service.port,
        "GET",
        "/apm/skills/v1/packages/acme/web-skills/versions",
        Some(&alice),
        b"",
    );
    assert_eq!(reply.status, 200);
    let document: serde_json::Value =
        serde_json::from_slice(&reply.body).expect("the versions document");
    assert_eq!(
        document["versions"][0]["digest"],
        format!("sha256:{digest}"),
        "the served document carries the published digest"
    );

    support::stop(&mut service);
}

/// The native errors: what the registry refuses, the client refuses, in
/// its own words. Cedar's publish denial (403), the foreign account
/// (404), the manifest that does not name the identity (422), the
/// traversal entry in a pre-built archive (422), the immutable version
/// (409), and the tampered lockfile — the client hashes the served bytes
/// and fails closed, naming both hashes.
#[test]
fn the_native_client_refuses_what_the_registry_refuses() {
    the_client_tools_or_panic();
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    deployment.seed_apm(&[("skills", vec![])]);
    let mut service = deployment.start(&[]);
    let (bridge, bundle) = the_tls_bridge(&root.join("bridge"), service.port);
    // The registry URL carries the repository prefix: the client appends
    // `/v1/packages/...` to exactly this base, and the credential
    // attaches only when the configured URL matches the destination.
    let registry_url = format!("https://127.0.0.1:{}/apm/skills", bridge.port);

    // The publisher as alice, permitted.
    let publisher_home = root.join("publisher-home");
    std::fs::create_dir_all(&publisher_home).expect("the client home");
    std::fs::copy(&bundle, publisher_home.join("ca-bundle.pem")).expect("the bundle");
    the_client_setup(
        &publisher_home,
        &registry_url,
        &support::token(FIRST_ACCOUNT, "alice"),
    );
    let skill_body = "---\nname: hello\ndescription: says hello\n---\n\n# hello\n";
    let project = the_publisher_project(&root, &registry_url, skill_body);
    let published = apm_run(
        &publisher_home,
        &project,
        &[
            "publish",
            "--package",
            "acme/web-skills",
            "--registry",
            "corp-main",
        ],
    )
    .expect("the first publish succeeds");
    let digest = the_published_digest(&published);

    // AC: Cedar's publish denial is a native error. carol is a verified
    // principal of the owning account that no policy permits; her client
    // is told the token cannot publish.
    let carol_home = root.join("carol-home");
    std::fs::create_dir_all(&carol_home).expect("the client home");
    std::fs::copy(&bundle, carol_home.join("ca-bundle.pem")).expect("the bundle");
    the_client_setup(
        &carol_home,
        &registry_url,
        &support::token(FIRST_ACCOUNT, "carol"),
    );
    // Carol publishes from a project the client can pack: the refusal she
    // meets is Cedar's, not a missing manifest of her own.
    let carol_project = the_publisher_project(&root, &registry_url, skill_body);
    let denied = apm_run(
        &carol_home,
        &carol_project,
        &[
            "publish",
            "--package",
            "acme/web-skills",
            "--registry",
            "corp-main",
        ],
    )
    .expect_any_failure("the publish of an unauthorized principal");
    assert!(
        denied.contains("Forbidden") || denied.contains("403") || denied.contains("forbidden"),
        "the client is told the publish is denied:\n{denied}"
    );

    // AC: the foreign account is an absence. bob is permitted in his own
    // account, but the repository belongs to acme: the client is told
    // nothing exists there.
    let bob_home = root.join("bob-home");
    std::fs::create_dir_all(&bob_home).expect("the client home");
    std::fs::copy(&bundle, bob_home.join("ca-bundle.pem")).expect("the bundle");
    the_client_setup(
        &bob_home,
        &registry_url,
        &support::token(SECOND_ACCOUNT, "bob"),
    );
    let foreign = apm_run(
        &bob_home,
        &project,
        &[
            "publish",
            "--package",
            "acme/web-skills",
            "--registry",
            "corp-main",
        ],
    )
    .expect_any_failure("the publish from a foreign account");
    assert!(
        foreign.contains("404") || foreign.contains("not found") || foreign.contains("Not Found"),
        "the client is told the repository is an absence:\n{foreign}"
    );

    // AC: the manifest that does not name the identity is refused before
    // any byte is committed, and the client carries the refusal. The
    // client packs the project and PUTs wherever --package says: the
    // server is the one that demands the manifest name the identity.
    let mismatched = apm_run(
        &publisher_home,
        &project,
        &[
            "publish",
            "--package",
            "acme/where-else",
            "--registry",
            "corp-main",
        ],
    )
    .expect_any_failure("a manifest naming another identity");
    assert!(
        mismatched.contains("acme/web-skills")
            || mismatched.contains("422")
            || mismatched.contains("validation"),
        "the refusal names the manifest identity:\n{mismatched}"
    );

    // AC: a traversal entry in a pre-built archive is refused: nothing is
    // published, and the client carries the refusal.
    let traversal = a_package_with_traversal(&the_manifest("acme/web-skills", "1.0.0"));
    let traversal_zip = root.join("traversal.zip");
    std::fs::write(&traversal_zip, &traversal).expect("the fixture is written");
    let poisoned = apm_run(
        &publisher_home,
        &project,
        &[
            "publish",
            "--package",
            "acme/web-skills",
            "--zip",
            traversal_zip.to_string_lossy().as_ref(),
            "--registry",
            "corp-main",
        ],
    )
    .expect_any_failure("an archive with a traversal entry");
    // The client renders the problem's title in its own words ("Registry
    // rejected the package (validation failed)"): the title is the one
    // the v1 reference fixes for a refused publish, and the reason stays
    // in `extensions.errors[]` on the wire, proven at protocol level.
    assert!(
        poisoned.contains("validation failed") || poisoned.contains("escape.yml"),
        "the refusal is the validation of the dialect:\n{poisoned}"
    );

    // AC: the version is immutable. A second publication of the same
    // coordinates with other bytes is a 409 the client reports in its own
    // words.
    let bumped = the_publisher_project(
        &root,
        &registry_url,
        &(skill_body.to_owned() + "\nchanged\n"),
    );
    let republished = apm_run(
        &publisher_home,
        &bumped,
        &[
            "publish",
            "--package",
            "acme/web-skills",
            "--registry",
            "corp-main",
        ],
    )
    .expect_any_failure("the immutable republish");
    assert!(
        republished.contains("immutable") || republished.contains("409"),
        "the client is told the version is immutable:\n{republished}"
    );

    // AC: the client hashes the served bytes against the lockfile and
    // fails closed. A lockfile whose `resolved_hash` was tampered makes
    // the fresh download fail with the client's own digest error, naming
    // the digest it really got.
    let consumer_home = root.join("consumer-home");
    std::fs::create_dir_all(&consumer_home).expect("the client home");
    std::fs::copy(&bundle, consumer_home.join("ca-bundle.pem")).expect("the bundle");
    the_client_setup(
        &consumer_home,
        &registry_url,
        &support::token(FIRST_ACCOUNT, "alice"),
    );
    let consumer = the_consumer_project(&root, &registry_url, "1.0.0");
    apm_run(
        &consumer_home,
        &consumer,
        &["install", "--target", "agent-skills"],
    )
    .expect("the first install succeeds");
    let lock_path = consumer.join("apm.lock.yaml");
    let lock = std::fs::read_to_string(&lock_path).expect("the lockfile");
    assert!(
        lock.contains(&digest),
        "the lockfile pins the published digest: {lock}"
    );
    std::fs::write(&lock_path, lock.replace(&digest, &"f".repeat(64)))
        .expect("the tampered lockfile is written");
    std::fs::remove_dir_all(consumer.join("apm_modules")).ok();
    std::fs::remove_dir_all(consumer.join(".agents")).ok();
    let mismatched = apm_run(
        &consumer_home,
        &consumer,
        &["install", "--target", "agent-skills", "--frozen"],
    )
    .expect_any_failure("an install against a tampered hash");
    assert!(
        mismatched.contains("sha256 mismatch"),
        "the client's own digest verification refused the download:\n{mismatched}"
    );
    assert!(
        mismatched.contains(&digest),
        "the error names the digest it really got:\n{mismatched}"
    );

    support::stop(&mut service);
}

/// Raw HTTP `PUT` wire contract:
/// - missing / wrong Content-Type -> `415` problem+json;
/// - invalid archives (no skills, empty/garbage SKILL.md, traversal) -> `422`
///   problem+json with non-empty `extensions.errors[]`;
/// - valid archive with `zip -r` directory entries (M5) and percent-encoded
///   version `1.0.0%2Bbuild` (M4) -> `201` + downloadable at decoded selector;
/// - idempotent retry with identical bytes -> `201` preserving original
///   `published_at` (M1);
/// - conflicting retry with different bytes -> `409` pre-CAS without
///   mutating the published bytes (M1);
/// - over-limit `Content-Length` -> `413` problem+json, never `422` (M2).
#[test]
fn raw_http_put_validates_enforces_immutability_idempotency_and_decodes_versions() {
    let deployment = Deployment::new();
    deployment.seed_apm(&[("skills", vec![])]);
    let mut service = deployment.start(&[]);
    let port = service.port;
    let alice = bearer(&support::token(FIRST_ACCOUNT, "alice"));

    let valid = a_package_with_directories(&the_manifest("acme/web-skills", "1.0.0+build"));

    // Missing Content-Type -> 415 problem+json.
    let missing_ct = request(
        port,
        "PUT",
        "/apm/skills/v1/packages/acme/web-skills/versions/1.0.0%2Bbuild",
        Some(&alice),
        &valid,
    );
    assert_eq!(
        missing_ct.status, 415,
        "missing Content-Type must be refused with 415"
    );
    assert_eq!(
        missing_ct.headers.get("content-type").map(String::as_str),
        Some("application/problem+json")
    );

    // Wrong Content-Type -> 415 problem+json.
    let wrong_ct = request_with_content_type(
        port,
        "PUT",
        "/apm/skills/v1/packages/acme/web-skills/versions/1.0.0%2Bbuild",
        Some(&alice),
        "application/json",
        &valid,
    );
    assert_eq!(
        wrong_ct.status, 415,
        "application/json Content-Type must be refused with 415"
    );

    // Invalid archives -> 422 problem+json with `extensions.errors[]`.
    let manifest = the_manifest("acme/web-skills", "1.0.0+build");
    for (case, payload) in [
        ("no-skills", a_package_without_skills(&manifest)),
        ("empty-skill", a_package_with_skill(&manifest, b"")),
        (
            "garbage-skill",
            a_package_with_skill(&manifest, b"\x00\x01\x02 garbage"),
        ),
        ("traversal", a_package_with_traversal(&manifest)),
    ] {
        let reply = request_with_content_type(
            port,
            "PUT",
            "/apm/skills/v1/packages/acme/web-skills/versions/1.0.0%2Bbuild",
            Some(&alice),
            "application/zip",
            &payload,
        );
        assert_eq!(
            reply.status,
            422,
            "invalid case `{case}` must answer 422: {}",
            String::from_utf8_lossy(&reply.body)
        );
        assert_eq!(
            reply.headers.get("content-type").map(String::as_str),
            Some("application/problem+json")
        );
        let problem: serde_json::Value = serde_json::from_slice(&reply.body).expect("problem json");
        let errors = problem["extensions"]["errors"]
            .as_array()
            .expect("extensions.errors[] present on 422");
        assert!(
            !errors.is_empty(),
            "extensions.errors[] must be non-empty for `{case}`: {problem}"
        );
    }

    // Over-limit Content-Length -> 413 Payload Too Large, never 422 (M2).
    let oversize = (hodei_catalog::apm::MAX_ARCHIVE_BYTES + 1).to_string();
    let too_large = request_with_headers(
        port,
        "PUT",
        "/apm/skills/v1/packages/acme/web-skills/versions/1.0.0%2Bbuild",
        Some(&alice),
        &[
            ("Content-Type", "application/zip"),
            ("Content-Length", &oversize),
        ],
        b"",
    );
    assert_eq!(
        too_large.status,
        413,
        "over-limit upload must answer 413 Payload Too Large: {}",
        String::from_utf8_lossy(&too_large.body)
    );
    assert_eq!(
        too_large.headers.get("content-type").map(String::as_str),
        Some("application/problem+json")
    );

    // Valid publish with directory entries (M5) and percent-encoded `+`
    // version `1.0.0%2Bbuild` (M4) -> 201 Created.
    let first = request_with_content_type(
        port,
        "PUT",
        "/apm/skills/v1/packages/acme/web-skills/versions/1.0.0%2Bbuild",
        Some(&alice),
        "application/zip",
        &valid,
    );
    assert_eq!(
        first.status,
        201,
        "valid PUT with dir entries and encoded version must answer 201: {}",
        String::from_utf8_lossy(&first.body)
    );
    let first_doc: serde_json::Value = serde_json::from_slice(&first.body).expect("201 json");
    assert_eq!(first_doc["package"], "acme/web-skills");
    assert_eq!(first_doc["version"], "1.0.0+build");
    assert_eq!(
        first_doc["digest"],
        format!("sha256:{}", sha256_hex(&valid))
    );
    assert_eq!(first_doc["size_bytes"], valid.len() as u64);
    let original_published_at = first_doc["published_at"]
        .as_str()
        .expect("published_at")
        .to_string();

    // Download via the same percent-encoded version succeeds with exact bytes.
    let download = request(
        port,
        "GET",
        "/apm/skills/v1/packages/acme/web-skills/versions/1.0.0%2Bbuild/download",
        Some(&alice),
        b"",
    );
    assert_eq!(download.status, 200, "encoded version downloads cleanly");
    assert_eq!(download.body, valid, "downloaded bytes match published zip");

    // Idempotent retry after >1s with identical bytes -> 201 with the
    // ORIGINAL `published_at` timestamp (M1, not a fresh `Utc::now()`).
    std::thread::sleep(Duration::from_millis(1200));
    let retry = request_with_content_type(
        port,
        "PUT",
        "/apm/skills/v1/packages/acme/web-skills/versions/1.0.0%2Bbuild",
        Some(&alice),
        "application/zip",
        &valid,
    );
    assert_eq!(retry.status, 201, "idempotent same-bytes retry answers 201");
    let retry_doc: serde_json::Value = serde_json::from_slice(&retry.body).expect("retry json");
    assert_eq!(
        retry_doc["published_at"].as_str(),
        Some(original_published_at.as_str()),
        "idempotent retry must preserve the original published_at timestamp"
    );

    // Different bytes for the same version -> 409 Conflict (immutability),
    // and original bytes remain untouched.
    let different = a_package(&manifest);
    assert_ne!(different, valid, "different zip bytes");
    let conflict = request_with_content_type(
        port,
        "PUT",
        "/apm/skills/v1/packages/acme/web-skills/versions/1.0.0%2Bbuild",
        Some(&alice),
        "application/zip",
        &different,
    );
    assert_eq!(
        conflict.status, 409,
        "republishing same version with different bytes must answer 409"
    );
    assert_eq!(
        conflict.headers.get("content-type").map(String::as_str),
        Some("application/problem+json")
    );
    let after_conflict = request(
        port,
        "GET",
        "/apm/skills/v1/packages/acme/web-skills/versions/1.0.0%2Bbuild/download",
        Some(&alice),
        b"",
    );
    assert_eq!(after_conflict.status, 200);
    assert_eq!(
        after_conflict.body, valid,
        "original published bytes must be unchanged after 409"
    );

    // YAML alias amplification bomb on the wire -> 422 problem+json in bounded
    // time (B4).
    let yaml_bomb_manifest = concat!(
        "name: acme/web-skills\n",
        "version: 3.0.0\n",
        "a: &a [x,x,x,x,x,x,x,x,x,x]\n",
        "b: &b [*a,*a,*a,*a,*a,*a,*a,*a,*a,*a]\n",
        "c: [*b,*b,*b,*b,*b,*b,*b,*b,*b,*b]\n",
    );
    let yaml_bomb_zip = a_package(yaml_bomb_manifest);
    let bomb_reply = request_with_content_type(
        port,
        "PUT",
        "/apm/skills/v1/packages/acme/web-skills/versions/3.0.0",
        Some(&alice),
        "application/zip",
        &yaml_bomb_zip,
    );
    assert_eq!(
        bomb_reply.status,
        422,
        "YAML alias bomb must be refused with 422: {}",
        String::from_utf8_lossy(&bomb_reply.body)
    );

    // M1 concurrent idempotent race: two concurrent PUTs with IDENTICAL bytes
    // targeting a fresh version `2.0.0` must both answer `201` with the same
    // digest and committed `published_at` (never a spurious `409`).
    let concurrent_pkg = a_package(&the_manifest("acme/web-skills", "2.0.0"));
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let barrier = std::sync::Arc::clone(&barrier);
        let auth = alice.clone();
        let body = concurrent_pkg.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            request_with_content_type(
                port,
                "PUT",
                "/apm/skills/v1/packages/acme/web-skills/versions/2.0.0",
                Some(&auth),
                "application/zip",
                &body,
            )
        }));
    }
    let replies: Vec<Reply> = handles
        .into_iter()
        .map(|h| h.join().expect("thread finishes"))
        .collect();
    for (idx, reply) in replies.iter().enumerate() {
        assert_eq!(
            reply.status,
            201,
            "concurrent identical PUT #{idx} must answer 201, got {}: {}",
            reply.status,
            String::from_utf8_lossy(&reply.body)
        );
    }
    let doc_a: serde_json::Value = serde_json::from_slice(&replies[0].body).expect("doc_a");
    let doc_b: serde_json::Value = serde_json::from_slice(&replies[1].body).expect("doc_b");
    assert_eq!(doc_a["digest"], doc_b["digest"]);
    assert_eq!(
        doc_a["published_at"], doc_b["published_at"],
        "concurrent identical PUTs must agree on committed published_at"
    );

    support::stop(&mut service);
}

/// Proxy and group refusals + Cedar-before-mode defense (B5 + M3):
/// - unauthorized caller (`carol`) on `apm` proxy/group gets `403` on GET,
///   HEAD and PUT (Cedar runs BEFORE mode check — no mode oracle);
/// - authorized caller (`alice`) on `apm` proxy/group gets `404` on GET
///   (the proxy cannot reach its upstream and the group has nothing to
///   serve) and `405` on PUT (no client writes);
/// - catalog creation API accepts `format: "apm"` with `mode: "proxy"` or
///   `mode: "group"` (201), and refuses a group that declares no members
///   (400).
#[test]
fn proxy_and_group_refusals_and_cedar_before_mode_oracle_defense() {
    let deployment = Deployment::new();
    deployment.seed_apm(&[("skills-hosted", vec![])]);
    deployment.seed_repositories(&[serde_json::json!({
        "key": "skills-proxy",
        "format": "apm",
        "proxy": {
            "upstream": {
                "id": "upstream-skills",
                "url": "https://upstream.example.invalid/",
                "scopes": ["/"]
            }
        }
    })]);
    deployment.seed_groups_raw(&[serde_json::json!({
        "key": "skills-group",
        "format": "apm",
        "members": ["skills-hosted"]
    })]);

    // Policy: alice may download, upload and create repositories; carol has
    // NO permissions at all.
    deployment.write_policy(&format!(
        "permit(principal == Iam::User::\"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice\", action == Artifacts::Action::\"DownloadAsset\", resource);\n\
         permit(principal == Iam::User::\"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice\", action == Artifacts::Action::\"UploadAsset\", resource);\n\
         permit(principal == Iam::User::\"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice\", action == Artifacts::Action::\"CreateRepository\", resource);\n"
    ));

    let mut service = deployment.start(&[]);
    let port = service.port;
    let alice = bearer(&support::token(FIRST_ACCOUNT, "alice"));
    let carol = bearer(&support::token(FIRST_ACCOUNT, "carol"));
    let valid = a_package(&the_manifest("acme/web-skills", "1.0.0"));

    // B5: unauthorized carol gets 403 on proxy and group for GET, HEAD and
    // PUT — never 404/405, so she cannot probe repository mode.
    for repo in ["skills-proxy", "skills-group"] {
        for (method, path) in [
            (
                "GET",
                format!("/apm/{repo}/v1/packages/acme/web-skills/versions"),
            ),
            (
                "HEAD",
                format!("/apm/{repo}/v1/packages/acme/web-skills/versions/1.0.0/download"),
            ),
        ] {
            let reply = request(port, method, &path, Some(&carol), b"");
            assert_eq!(
                reply.status,
                403,
                "carol {method} on `{repo}` must answer 403 (Cedar before mode), got {}: {}",
                reply.status,
                String::from_utf8_lossy(&reply.body)
            );
            assert_eq!(
                reply.headers.get("content-type").map(String::as_str),
                Some("application/problem+json")
            );
        }

        let put_denied = request_with_content_type(
            port,
            "PUT",
            &format!("/apm/{repo}/v1/packages/acme/web-skills/versions/1.0.0"),
            Some(&carol),
            "application/zip",
            &valid,
        );
        assert_eq!(
            put_denied.status, 403,
            "carol PUT on `{repo}` must answer 403"
        );

        // Authorized alice: the group is served since HSP-382, and its
        // member holds no package, so the read is an absence (404). The
        // proxy **is** served since HSP-379, so its read goes to the
        // upstream that the configuration declares, and that upstream is
        // not one this deployment may reach (the egress list is empty):
        // the answer is a 502 and not an absence. The PUT is a 405 on
        // both (a repository kind that does not accept client writes).
        let expected_get = if repo == "skills-group" { 404 } else { 502 };
        let get_unsupported = request(
            port,
            "GET",
            &format!("/apm/{repo}/v1/packages/acme/web-skills/versions"),
            Some(&alice),
            b"",
        );
        assert_eq!(
            get_unsupported.status, expected_get,
            "alice GET on `{repo}` must answer {expected_get}"
        );
        assert_eq!(
            get_unsupported
                .headers
                .get("content-type")
                .map(String::as_str),
            Some("application/problem+json")
        );

        let put_refused = request_with_content_type(
            port,
            "PUT",
            &format!("/apm/{repo}/v1/packages/acme/web-skills/versions/1.0.0"),
            Some(&alice),
            "application/zip",
            &valid,
        );
        assert_eq!(
            put_refused.status, 405,
            "alice PUT on `{repo}` must answer 405"
        );
        assert_eq!(
            put_refused.headers.get("content-type").map(String::as_str),
            Some("application/problem+json")
        );
    }

    // The creation API accepts `apm` with `proxy` (201), a modality the
    // release serves since HSP-379, and with `group` (201), a modality it
    // serves since HSP-382. The proxy declares the upstream it resolves
    // against; the group declares the members it composes.
    let proxy_body = serde_json::json!({
        "name": "new-apm-proxy",
        "format": "apm",
        "mode": "proxy",
        "settings": {
            "proxy": {
                "upstream": {
                    "id": "upstream-skills",
                    "url": "https://upstream.example.invalid/",
                    "scopes": ["/"]
                }
            }
        }
    })
    .to_string();
    let reply = request_with_content_type(
        port,
        "POST",
        "/api/v1/catalog/repositories",
        Some(&alice),
        "application/json",
        proxy_body.as_bytes(),
    );
    assert_eq!(
        reply.status,
        201,
        "creating an apm proxy repository must be accepted: {}",
        String::from_utf8_lossy(&reply.body)
    );

    let group_body = serde_json::json!({
        "name": "new-apm-group",
        "format": "apm",
        "mode": "group",
        "settings": { "group": { "members": ["skills-hosted"] } }
    })
    .to_string();
    let reply = request_with_content_type(
        port,
        "POST",
        "/api/v1/catalog/repositories",
        Some(&alice),
        "application/json",
        group_body.as_bytes(),
    );
    assert_eq!(
        reply.status,
        201,
        "creating an apm group repository must be accepted: {}",
        String::from_utf8_lossy(&reply.body)
    );

    // A group that declares no members is refused: a composition without
    // members would have nothing to compose, and it is not a group.
    let group_body = serde_json::json!({
        "name": "new-apm-group-without-members",
        "format": "apm",
        "mode": "group",
    })
    .to_string();
    let reply = request_with_content_type(
        port,
        "POST",
        "/api/v1/catalog/repositories",
        Some(&alice),
        "application/json",
        group_body.as_bytes(),
    );
    assert_eq!(
        reply.status,
        400,
        "creating an apm group repository without members must be refused with 400: {}",
        String::from_utf8_lossy(&reply.body)
    );
    let text = String::from_utf8_lossy(&reply.body);
    assert!(
        text.contains("members"),
        "the 400 refusal names what the group does not declare: {text}"
    );

    support::stop(&mut service);
}
