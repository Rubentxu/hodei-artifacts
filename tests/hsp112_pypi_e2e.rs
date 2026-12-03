//! PyPI hosted, proxy and group of HSP-112, at the HTTP level.
//!
//! What is tested: the upload with the protocol `twine` speaks, the
//! index that negotiates HTML and JSON, the normalized name, the hash that is
//! checked against the bytes that arrived, the *yanked* state of a
//! version, the group that joins the projects of its members and the proxy
//! that brings the index from its upstream without returning the upstream's HTML.
//!
//! The real client (`twine` and `pip`) is in `hsp112_pypi_cli.rs`.

mod support;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::{Answer, Curl, Deployment, FIRST_ACCOUNT};

/// The catalog seeder.
#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

/// The upload separator.
const BOUNDARY: &str = "hodeipypiboundary";

/// The body of a `twine` upload: the fields and the file.
///
/// The fields are those `twine` sends: the action, the protocol
/// version, the name, the version and the hash.
fn the_upload(name: &str, version: &str, filename: &str, file: &[u8], sha256: &str) -> Vec<u8> {
    the_upload_with(name, version, filename, file, sha256, None)
}

/// The body of an upload, signed if requested.
///
/// `twine upload --sign` sends the signature as another part with a file
/// name: it is not a second distribution.
fn the_upload_with(
    name: &str,
    version: &str,
    filename: &str,
    file: &[u8],
    sha256: &str,
    signature: Option<&str>,
) -> Vec<u8> {
    let mut body: Vec<u8> = Vec::new();
    for (field, value) in [
        (":action", "file_upload"),
        ("protocol_version", "1"),
        ("name", name),
        ("version", version),
        ("metadata_version", "2.1"),
        ("requires_python", ">=3.9"),
        ("sha256_digest", sha256),
    ] {
        body.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\n\
                 Content-Disposition: form-data; name=\"{field}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{BOUNDARY}\r\n\
             Content-Disposition: form-data; name=\"content\"; filename=\"{filename}\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(file);
    body.extend_from_slice(b"\r\n");
    if let Some(signature) = signature {
        body.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\n\
                 Content-Disposition: form-data; name=\"gpg_signature\"; filename=\"{filename}.asc\"\r\n\
                 Content-Type: application/pgp-signature\r\n\r\n{signature}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

/// The hash of some bytes, in hexadecimal.
fn the_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A request to the service.
///
/// The body is always left in a file: a response without a body does not
/// say **what** the service served, it only says that it said something.
fn call(
    dir: &Path,
    port: u16,
    method: &str,
    path: &str,
    token: &str,
    extra: &[(&str, &str)],
    into: Option<&Path>,
) -> Answer {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let n = CALLS.fetch_add(1, Ordering::Relaxed);
    let target = match into {
        Some(file) => file.to_path_buf(),
        None => dir.join(format!("answer-{n}.bin")),
    };
    Curl::call_with_headers(port, method, path, token, None, extra, Some(&target)).run()
}

/// An upload to the service.
fn upload(dir: &Path, port: u16, repository: &str, token: &str, body: Vec<u8>) -> Answer {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let n = CALLS.fetch_add(1, Ordering::Relaxed);
    let sent = dir.join(format!("upload-{n}.bin"));
    let into = dir.join(format!("upload-answer-{n}.bin"));
    std::fs::write(&sent, body).expect("the upload body is written");
    Curl::call(
        port,
        "POST",
        &format!("/pypi/{repository}/"),
        token,
        Some(&sent),
        Some(&format!("multipart/form-data; boundary={BOUNDARY}")),
        Some(&into),
    )
    .run()
}

/// The JSON of a response.
fn json_of(answer: &Answer) -> Value {
    serde_json::from_slice(&answer.body).unwrap_or_else(|error| {
        panic!(
            "the body is not JSON ({error}): {}",
            String::from_utf8_lossy(&answer.body)
        )
    })
}

/// The text of a response.
fn text_of(answer: &Answer) -> String {
    String::from_utf8_lossy(&answer.body).into_owned()
}

#[test]
fn a_distribution_is_published_and_served_in_the_index() {
    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();

    let wheel = support::a_wheel("labpkg", "1.0", Some(">=3.9"));
    let hash = the_sha256(&wheel);
    let published = upload(
        dir,
        port,
        "pypi-hosted",
        &token,
        the_upload(
            "labpkg",
            "1.0",
            "labpkg-1.0-py3-none-any.whl",
            &wheel,
            &hash,
        ),
    );
    assert_eq!(published.status, 200, "{}", text_of(&published));
    assert_eq!(json_of(&published)["ok"], json!(true));

    // The JSON index: the hash, the URL and the Python version.
    let page = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/simple/labpkg/",
        &token,
        &[(
            "accept",
            "application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html;q=0.1",
        )],
        None,
    );
    assert_eq!(page.status, 200, "{}", text_of(&page));
    assert_eq!(
        page.header("content-type").as_deref(),
        Some("application/vnd.pypi.simple.v1+json")
    );
    let document = json_of(&page);
    assert_eq!(document["name"], json!("labpkg"));
    assert_eq!(document["meta"]["api-version"], json!("1.0"));
    assert_eq!(document["versions"], json!(["1.0"]));
    let files = document["files"].as_array().expect("the files");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["filename"], json!("labpkg-1.0-py3-none-any.whl"));
    assert_eq!(files[0]["hashes"]["sha256"], json!(hash));
    assert_eq!(files[0]["requires-python"], json!(">=3.9"));
    assert_eq!(files[0]["yanked"], json!(false));
    let url = files[0]["url"].as_str().expect("the url");
    assert!(url.contains("/pypi/pypi-hosted/files/labpkg/"), "{url}");

    // The HTML index: the same hash, in the fragment.
    let html = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/simple/labpkg/",
        &token,
        &[("accept", "text/html")],
        None,
    );
    assert_eq!(html.status, 200);
    assert_eq!(
        html.header("content-type").as_deref(),
        Some("text/html; charset=utf-8")
    );
    let page = text_of(&html);
    assert!(page.contains(&format!("#sha256={hash}")), "{page}");
    assert!(page.contains("data-requires-python=\"&gt;=3.9\""), "{page}");

    // The index carries its ETag, and with it it is not served again.
    let etag = html.header("etag").expect("the index has an ETag");
    let again = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/simple/labpkg/",
        &token,
        &[("accept", "text/html"), ("if-none-match", &etag)],
        None,
    );
    assert_eq!(again.status, 304);

    // The file is downloaded as it was published.
    let into = dir.join("downloaded.whl");
    let download = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/files/labpkg/labpkg-1.0-py3-none-any.whl",
        &token,
        &[],
        Some(&into),
    );
    assert_eq!(download.status, 200);
    assert_eq!(std::fs::read(&into).expect("the download"), wheel);
}

#[test]
fn the_project_name_is_normalized_the_same_way_everywhere() {
    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();

    // The metadata name and the file name are not the same: both are
    // the same project.
    let wheel = support::a_wheel("Lab.Pkg", "1.0", None);
    let hash = the_sha256(&wheel);
    let published = upload(
        dir,
        port,
        "pypi-hosted",
        &token,
        the_upload(
            "Lab.Pkg",
            "1.0",
            "lab_pkg-1.0-py3-none-any.whl",
            &wheel,
            &hash,
        ),
    );
    assert_eq!(published.status, 200, "{}", text_of(&published));

    for name in ["lab-pkg", "lab_pkg", "Lab.Pkg", "LAB--PKG"] {
        let page = call(
            dir,
            port,
            "GET",
            &format!("/pypi/pypi-hosted/simple/{name}/"),
            &token,
            &[("accept", "application/vnd.pypi.simple.v1+json")],
            None,
        );
        assert_eq!(
            page.status,
            200,
            "the project {name} is not served: {}",
            text_of(&page)
        );
        assert_eq!(json_of(&page)["name"], json!("lab-pkg"));
    }
    // A project that does not exist is not invented.
    let missing = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/simple/labpkg/",
        &token,
        &[],
        None,
    );
    assert_eq!(missing.status, 404);
}

#[test]
fn an_upload_whose_hash_is_not_the_one_of_its_content_is_refused() {
    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();

    let wheel = support::a_wheel("labpkg", "1.0", None);
    let lying = "0".repeat(64);
    let published = upload(
        dir,
        port,
        "pypi-hosted",
        &token,
        the_upload(
            "labpkg",
            "1.0",
            "labpkg-1.0-py3-none-any.whl",
            &wheel,
            &lying,
        ),
    );
    assert_eq!(published.status, 400, "{}", text_of(&published));
    // What was not published does not appear in the index.
    let page = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/simple/labpkg/",
        &token,
        &[],
        None,
    );
    assert_eq!(page.status, 404);
}

#[test]
fn an_upload_that_carries_two_distributions_is_refused() {
    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();

    let wheel = support::a_wheel("labpkg", "1.0", None);
    let hash = the_sha256(&wheel);
    // Two file parts: one is not chosen, it is refused.
    let mut body = the_upload(
        "labpkg",
        "1.0",
        "labpkg-1.0-py3-none-any.whl",
        &wheel,
        &hash,
    );
    let second = format!(
        "--{BOUNDARY}\r\n\
         Content-Disposition: form-data; name=\"content\"; filename=\"labpkg-2.0-py3-none-any.whl\"\r\n\
         Content-Type: application/octet-stream\r\n\r\n"
    );
    let end = body.len() - format!("\r\n--{BOUNDARY}--\r\n").len();
    body.truncate(end);
    body.extend_from_slice(second.as_bytes());
    body.extend_from_slice(&wheel);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());

    let published = upload(dir, port, "pypi-hosted", &token, body);
    assert_eq!(published.status, 400, "{}", text_of(&published));
}

#[test]
fn a_yanked_version_is_marked_and_still_downloadable() {
    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();

    for version in ["1.0", "2.0"] {
        let wheel = support::a_wheel("labpkg", version, None);
        let hash = the_sha256(&wheel);
        let published = upload(
            dir,
            port,
            "pypi-hosted",
            &token,
            the_upload(
                "labpkg",
                version,
                &format!("labpkg-{version}-py3-none-any.whl"),
                &wheel,
                &hash,
            ),
        );
        assert_eq!(published.status, 200, "{}", text_of(&published));
    }

    // Yank version 2.0.
    let into = dir.join("yank.json");
    std::fs::write(
        &into,
        serde_json::to_vec(&json!({
            "project": "labpkg",
            "version": "2.0",
            "yanked": true,
            "reason": "the wheel was broken",
        }))
        .expect("the body"),
    )
    .expect("the body is written");
    let yank = Curl::call(
        port,
        "POST",
        "/pypi/pypi-hosted/yank",
        &token,
        Some(&into),
        Some("application/json"),
        Some(&dir.join("yank-answer.bin")),
    )
    .run();
    assert_eq!(yank.status, 200, "{}", text_of(&yank));

    // The index says 2.0 is yanked, and 1.0 is not.
    let page = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/simple/labpkg/",
        &token,
        &[("accept", "application/vnd.pypi.simple.v1+json")],
        None,
    );
    assert_eq!(page.status, 200);
    let document = json_of(&page);
    let files = document["files"].as_array().expect("the files");
    let yanked: Vec<&Value> = files
        .iter()
        .filter(|file| file["yanked"].is_string())
        .collect();
    assert_eq!(yanked.len(), 1, "{document}");
    assert_eq!(yanked[0]["filename"], json!("labpkg-2.0-py3-none-any.whl"));
    assert_eq!(yanked[0]["yanked"], json!("the wheel was broken"));

    // And the HTML says it the other way.
    let html = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/simple/labpkg/",
        &token,
        &[("accept", "text/html")],
        None,
    );
    let page = text_of(&html);
    assert!(
        page.contains("data-yanked=\"the wheel was broken\""),
        "{page}"
    );

    // What is yanked can still be downloaded: exactly that version is requested.
    let download = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/files/labpkg/labpkg-2.0-py3-none-any.whl",
        &token,
        &[],
        None,
    );
    assert_eq!(download.status, 200);
}

#[test]
fn a_group_joins_the_projects_of_its_members() {
    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-one", Value::Null), ("pypi-two", Value::Null)]);
    deployment.seed_pypi_groups(&[("pypi-all", &["pypi-one", "pypi-two"])]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();

    for (repository, name) in [("pypi-one", "onepkg"), ("pypi-two", "twopkg")] {
        let wheel = support::a_wheel(name, "1.0", None);
        let hash = the_sha256(&wheel);
        let published = upload(
            dir,
            port,
            repository,
            &token,
            the_upload(
                name,
                "1.0",
                &format!("{name}-1.0-py3-none-any.whl"),
                &wheel,
                &hash,
            ),
        );
        assert_eq!(published.status, 200, "{}", text_of(&published));
    }

    // The group has both projects.
    let index = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-all/simple/",
        &token,
        &[("accept", "application/vnd.pypi.simple.v1+json")],
        None,
    );
    assert_eq!(index.status, 200);
    let document = json_of(&index);
    let names: Vec<&str> = document["projects"]
        .as_array()
        .expect("the projects")
        .iter()
        .filter_map(|project| project["name"].as_str())
        .collect();
    assert!(names.contains(&"onepkg"), "{document}");
    assert!(names.contains(&"twopkg"), "{document}");

    // And the file comes from the member that has it.
    let download = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-all/files/twopkg/twopkg-1.0-py3-none-any.whl",
        &token,
        &[],
        None,
    );
    assert_eq!(download.status, 200, "{}", text_of(&download));
}

#[test]
fn a_proxy_serves_the_index_of_its_upstream_without_its_html() {
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    // The upstream serves the Simple API JSON when JSON is requested,
    // and its own HTML when not. What comes out of here is always
    // ours: the upstream's HTML is not returned, and its values are
    // escaped.
    let wheel = support::a_wheel("labpkg", "1.0", None);
    let hash = the_sha256(&wheel);
    let upstream = start_upstream_on(|port| {
        let mut pages: Pages = HashMap::new();
        pages.insert(
            "/simple/labpkg".to_string(),
            (
                serde_json::to_vec(&json!({
                    "meta": {"api-version": "1.0"},
                    "name": "labpkg",
                    "files": [{
                        "filename": "labpkg-1.0-py3-none-any.whl",
                        "url": format!("http://127.0.0.1:{port}/packages/labpkg-1.0-py3-none-any.whl"),
                        "hashes": {"sha256": hash},
                        "requires-python": "\"><script>alert(1)</script>",
                    }],
                }))
                .expect("the document"),
                b"<html><body><script>alert('the upstream')</script></body></html>".to_vec(),
            ),
        );
        pages.insert(
            "/packages/labpkg-1.0-py3-none-any.whl".to_string(),
            (wheel.clone(), wheel.clone()),
        );
        pages
    });
    let port = upstream.port;

    deployment.seed_pypi_proxies(&[(
        "pypi-central",
        json!({
            "upstream": {
                "id": "central",
                "url": format!("http://127.0.0.1:{port}/simple/"),
                "scopes": ["/"],
                "max_bytes": 1048576,
            },
        }),
    )]);
    let allowed = format!("127.0.0.1:{port};private;http");
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let service_port = service.port;
    let dir = deployment.directory.path();

    // The proxy index is written by the service, not by the upstream.
    let page = call(
        dir,
        service_port,
        "GET",
        "/pypi/pypi-central/simple/labpkg/",
        &token,
        &[("accept", "text/html")],
        None,
    );
    assert_eq!(page.status, 200, "{}", text_of(&page));
    let html = text_of(&page);
    assert!(
        !html.contains("<script>"),
        "the upstream wrote HTML: {html}"
    );
    assert!(html.contains("&lt;script&gt;"), "{html}");
    // And the HTML is ours: the URL belongs to this surface.
    assert!(html.contains("/pypi/pypi-central/files/labpkg/"), "{html}");

    // The file comes from the upstream, and its hash is the one the index said.
    let into = root.join("from-proxy.whl");
    let download = call(
        dir,
        service_port,
        "GET",
        "/pypi/pypi-central/files/labpkg/labpkg-1.0-py3-none-any.whl",
        &token,
        &[],
        Some(&into),
    );
    assert_eq!(download.status, 200, "{}", text_of(&download));
    assert_eq!(std::fs::read(&into).expect("the download"), wheel);

    // The upstream received one request per path: the project page was
    // requested once, and the file download did not request it again.
    assert_eq!(upstream.asked_for("/simple/labpkg"), 1);
    assert_eq!(
        upstream.asked_for("/packages/labpkg-1.0-py3-none-any.whl"),
        1
    );
}

#[test]
fn a_write_without_a_credential_is_refused() {
    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-hosted", Value::Null)]);
    let service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();

    let wheel = support::a_wheel("labpkg", "1.0", None);
    let hash = the_sha256(&wheel);
    let published = upload(
        dir,
        port,
        "pypi-hosted",
        "",
        the_upload(
            "labpkg",
            "1.0",
            "labpkg-1.0-py3-none-any.whl",
            &wheel,
            &hash,
        ),
    );
    assert_eq!(published.status, 401);
}

#[test]
fn a_proxy_does_not_accept_writes() {
    let deployment = Deployment::new();
    deployment.seed_pypi_proxies(&[(
        "pypi-central",
        json!({
            "upstream": {
                "id": "central",
                "url": "http://127.0.0.1:1/simple/",
                "scopes": ["/"],
            },
        }),
    )]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();

    let wheel = support::a_wheel("labpkg", "1.0", None);
    let hash = the_sha256(&wheel);
    let published = upload(
        dir,
        port,
        "pypi-central",
        &token,
        the_upload(
            "labpkg",
            "1.0",
            "labpkg-1.0-py3-none-any.whl",
            &wheel,
            &hash,
        ),
    );
    assert_eq!(published.status, 405);
}

/// A distribution of more than two megabytes is published.
///
/// The web server's default limit is two megabytes, and a
/// real distribution does not fit in two. The limit that rules is the
/// configured one, and the service enforces it.
#[test]
fn a_distribution_bigger_than_two_megabytes_is_published() {
    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();

    let wheel = support::a_big_wheel("bigpkg", "1.0", None, 3 * 1024 * 1024);
    assert!(wheel.len() > 2 * 1024 * 1024, "the wheel is not big enough");
    let hash = the_sha256(&wheel);
    let published = upload(
        dir,
        port,
        "pypi-hosted",
        &token,
        the_upload(
            "bigpkg",
            "1.0",
            "bigpkg-1.0-py3-none-any.whl",
            &wheel,
            &hash,
        ),
    );
    assert_eq!(published.status, 200, "{}", text_of(&published));

    // And it is downloaded just as it was published.
    let into = dir.join("big.whl");
    let download = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/files/bigpkg/bigpkg-1.0-py3-none-any.whl",
        &token,
        &[],
        Some(&into),
    );
    assert_eq!(download.status, 200);
    assert_eq!(std::fs::read(&into).expect("the download"), wheel);
}

/// A range of the content is served as a range.
///
/// Today's `pip` asks for a range so as not to download the same thing twice, and a
/// range that does not fit is reported as not fitting.
#[test]
fn a_range_asks_for_a_part_of_the_distribution() {
    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();

    let wheel = support::a_wheel("labpkg", "1.0", None);
    let hash = the_sha256(&wheel);
    let published = upload(
        dir,
        port,
        "pypi-hosted",
        &token,
        the_upload(
            "labpkg",
            "1.0",
            "labpkg-1.0-py3-none-any.whl",
            &wheel,
            &hash,
        ),
    );
    assert_eq!(published.status, 200, "{}", text_of(&published));

    // The beginning of the file.
    let into = dir.join("part.whl");
    let part = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/files/labpkg/labpkg-1.0-py3-none-any.whl",
        &token,
        &[("range", "bytes=0-9")],
        Some(&into),
    );
    assert_eq!(part.status, 206);
    assert_eq!(
        part.header("content-range").as_deref(),
        Some(format!("bytes 0-9/{}", wheel.len()).as_str())
    );
    assert_eq!(std::fs::read(&into).expect("the part"), wheel[..10]);

    // A range that does not fit: it is refused.
    let impossible = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/files/labpkg/labpkg-1.0-py3-none-any.whl",
        &token,
        &[("range", "bytes=99999999-")],
        None,
    );
    assert_eq!(impossible.status, 416);
    // And it says how much there is: RFC 9110 requires the `Content-Range` of an
    // unsatisfiable range to state the length of what exists.
    assert_eq!(
        impossible.header("content-range").as_deref(),
        Some(format!("bytes */{}", wheel.len()).as_str())
    );
}

/// An upload that exceeds the limit is refused.
///
/// The limit is applied in two layers: the transport caps the whole body
/// --the `multipart` envelope included-- and the handler caps the bytes of the
/// file. Both answer `413`.
#[test]
fn an_upload_bigger_than_the_limit_is_refused() {
    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    // The configured limit is 64 KiB.
    let service = deployment.start(&[("HODEI_SERVER__MAX_BODY_SIZE", "65536")]);
    let port = service.port;
    let dir = deployment.directory.path();

    // A file that exceeds the limit: the handler says so, as it is the one that
    // counts the file's bytes.
    let wheel = support::a_big_wheel("bigpkg", "1.0", None, 128 * 1024);
    let hash = the_sha256(&wheel);
    let refused = upload(
        dir,
        port,
        "pypi-hosted",
        &token,
        the_upload(
            "bigpkg",
            "1.0",
            "bigpkg-1.0-py3-none-any.whl",
            &wheel,
            &hash,
        ),
    );
    assert_eq!(refused.status, 413, "{}", text_of(&refused));

    // An envelope with a giant header is not counted by the handler--which
    // only counts the field bytes--: the transport cuts it off. Without
    // that cap, the upload would be published: the `413` is the proof that the
    // whole body has a limit.
    let wheel = support::a_wheel("hugepkg", "1.0", None);
    let hash = the_sha256(&wheel);
    let cut = upload(
        dir,
        port,
        "pypi-hosted",
        &token,
        the_upload_with_a_giant_header(
            "hugepkg",
            "1.0",
            "hugepkg-1.0-py3-none-any.whl",
            &wheel,
            &hash,
        ),
    );
    assert_eq!(cut.status, 413, "{}", text_of(&cut));

    // And nothing was published.
    let index = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/simple/",
        &token,
        &[],
        None,
    );
    assert_eq!(index.status, 200);
    assert!(!text_of(&index).contains("bigpkg"), "{}", text_of(&index));
    assert!(!text_of(&index).contains("hugepkg"), "{}", text_of(&index));
}

/// An upload whose envelope carries a giant header.
///
/// The part's header is not a field: the handler does not count it, and
/// without a cap at the transport it would accumulate in memory without limit.
fn the_upload_with_a_giant_header(
    name: &str,
    version: &str,
    filename: &str,
    file: &[u8],
    sha256: &str,
) -> Vec<u8> {
    let body = the_upload(name, version, filename, file, sha256);
    // A part with a huge header is prepended: the envelope has to
    // weigh more than the transport limit.
    let giant = format!(
        "--{BOUNDARY}\r\n\
         Content-Disposition: form-data; name=\"{}\"\r\n\r\nx\r\n",
        "x".repeat(1024 * 1024)
    );
    let mut with_giant = Vec::new();
    with_giant.extend_from_slice(giant.as_bytes());
    with_giant.extend_from_slice(&body);
    with_giant
}

/// A wheel name that `pip` installs is published.
///
/// The build tag of a wheel is a digit followed by whatever
/// else: `1.5` is a valid tag and `pip` installs it. A name that
/// `pip` would install is not rejected at the door.
#[test]
fn a_wheel_with_a_build_tag_is_published() {
    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();

    let wheel = support::a_wheel("labpkg", "1.0", None);
    let hash = the_sha256(&wheel);
    let published = upload(
        dir,
        port,
        "pypi-hosted",
        &token,
        the_upload(
            "labpkg",
            "1.0",
            "labpkg-1.0-1.5-py3-none-any.whl",
            &wheel,
            &hash,
        ),
    );
    assert_eq!(published.status, 200, "{}", text_of(&published));

    // And the index announces it under that name.
    let index = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/simple/labpkg/",
        &token,
        &[],
        None,
    );
    assert_eq!(index.status, 200);
    assert!(
        text_of(&index).contains("labpkg-1.0-1.5-py3-none-any.whl"),
        "{}",
        text_of(&index)
    );
}

/// A local version is canonicalized as the PEP says.
///
/// `1.0+01` and `1.0+1` are the same version: the client may write the
/// first and the file name carry the second.
#[test]
fn a_local_version_is_canonicalized() {
    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();

    let wheel = support::a_wheel("labpkg", "1.0", None);
    let hash = the_sha256(&wheel);
    let published = upload(
        dir,
        port,
        "pypi-hosted",
        &token,
        the_upload(
            "labpkg",
            "1.0+01",
            "labpkg-1.0+1-py3-none-any.whl",
            &wheel,
            &hash,
        ),
    );
    assert_eq!(published.status, 200, "{}", text_of(&published));

    // The index announces the canonical version.
    let index = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/simple/labpkg/",
        &token,
        &[("accept", "application/vnd.pypi.simple.v1+json")],
        None,
    );
    assert_eq!(index.status, 200);
    let document = json_of(&index);
    let versions = document["versions"].as_array().expect("the versions");
    assert_eq!(
        versions,
        &vec![json!("1.0+1")],
        "{}",
        String::from_utf8_lossy(&index.body)
    );
}

/// The trust channel does not announce what it does not let serve.
///
/// The `trusted` channel only serves digests with an active grant. An
/// index that announces a distribution that cannot be downloaded is a
/// broken index.
#[test]
fn the_trusted_channel_does_not_announce_what_it_does_not_serve() {
    let deployment = Deployment::new();
    deployment.seed_pypi_trusted(&["pypi-trusted"], &[("pypi-trusted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();

    let wheel = support::a_wheel("labpkg", "1.0", None);
    let hash = the_sha256(&wheel);
    let published = upload(
        dir,
        port,
        "pypi-trusted",
        &token,
        the_upload(
            "labpkg",
            "1.0",
            "labpkg-1.0-py3-none-any.whl",
            &wheel,
            &hash,
        ),
    );
    assert_eq!(published.status, 200, "{}", text_of(&published));

    // The index does not announce the distribution: the channel does not admit it.
    let page = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-trusted/simple/labpkg/",
        &token,
        &[("accept", "application/vnd.pypi.simple.v1+json")],
        None,
    );
    assert_eq!(page.status, 200, "{}", text_of(&page));
    let document = json_of(&page);
    let files = document["files"].as_array().expect("the files");
    assert!(files.is_empty(), "the index announces what it cannot serve");

    // And the distribution is not downloaded.
    let download = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-trusted/files/labpkg/labpkg-1.0-py3-none-any.whl",
        &token,
        &[],
        None,
    );
    assert_eq!(download.status, 404);
}

/// The version is compared in its canonical form.
///
/// The client may write the version however it likes and the file
/// name carries it canonical: `1.0-2` and `1.0.post2` are the same version.
#[test]
fn a_version_that_is_not_canonical_is_accepted() {
    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();

    let sdist = support::an_sdist("labpkg", "1.0.post2", None);
    let hash = the_sha256(&sdist);
    let published = upload(
        dir,
        port,
        "pypi-hosted",
        &token,
        the_upload("labpkg", "1.0-2", "labpkg-1.0.post2.tar.gz", &sdist, &hash),
    );
    assert_eq!(published.status, 200, "{}", text_of(&published));

    // And the index says it with the canonical version.
    let page = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/simple/labpkg/",
        &token,
        &[("accept", "application/vnd.pypi.simple.v1+json")],
        None,
    );
    assert_eq!(page.status, 200, "{}", text_of(&page));
    assert_eq!(json_of(&page)["versions"], json!(["1.0.post2"]));
}

/// A signed upload is not taken for two distributions.
///
/// `twine upload --sign` sends the signature as another part with a file
/// name. It is not a second distribution: the surface does not store
/// signatures, and a signed upload is published like the others.
#[test]
fn a_signed_upload_is_not_taken_for_two_distributions() {
    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();

    let wheel = support::a_wheel("labpkg", "1.0", None);
    let hash = the_sha256(&wheel);
    let published = upload(
        dir,
        port,
        "pypi-hosted",
        &token,
        the_upload_with(
            "labpkg",
            "1.0",
            "labpkg-1.0-py3-none-any.whl",
            &wheel,
            &hash,
            Some("-----BEGIN PGP SIGNATURE-----\nnot-a-signature\n-----END PGP SIGNATURE-----\n"),
        ),
    );
    assert_eq!(published.status, 200, "{}", text_of(&published));

    // And the distribution is served like the others.
    let page = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/simple/labpkg/",
        &token,
        &[("accept", "application/vnd.pypi.simple.v1+json")],
        None,
    );
    assert_eq!(page.status, 200, "{}", text_of(&page));
    assert_eq!(json_of(&page)["versions"], json!(["1.0"]));
}

/// HSP-338: metadata budget is enforced separately from payload bytes, and an
/// aborted mid-flight upload leaves no orphan staging file or partial entry.
#[test]
fn upload_budget_separates_metadata_from_payload_and_cleans_aborted_staging() {
    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[
        ("HODEI_SERVER__MAX_BODY_SIZE", "65536"),
        ("HODEI_UPLOAD_BUDGET__MAX_METADATA_BYTES", "4096"),
    ]);
    let port = service.port;
    let dir = deployment.directory.path();

    // 1. Small wheel with an 8 KiB metadata field exceeds the 4 KiB metadata
    // budget even though total size is well below the 64 KiB payload cap -> 413.
    let wheel = support::a_wheel("metapkg", "1.0", None);
    let hash = the_sha256(&wheel);
    let mut big_meta = format!(
        "--{BOUNDARY}\r\n\
         Content-Disposition: form-data; name=\"description\"\r\n\r\n{}\r\n",
        "m".repeat(8192)
    )
    .into_bytes();
    big_meta.extend_from_slice(&the_upload(
        "metapkg",
        "1.0",
        "metapkg-1.0-py3-none-any.whl",
        &wheel,
        &hash,
    ));
    let refused = upload(dir, port, "pypi-hosted", &token, big_meta);
    assert_eq!(refused.status, 413, "{}", text_of(&refused));

    // 2. Mid-flight client disconnect after streaming 16 KiB of a wheel:
    // staging must be cleaned up automatically and no partial package published.
    let declared_len = 48 * 1024usize;
    let partial_prefix = format!(
        "--{BOUNDARY}\r\n\
         Content-Disposition: form-data; name=\":action\"\r\n\r\nfile_upload\r\n\
         --{BOUNDARY}\r\n\
         Content-Disposition: form-data; name=\"protocol_version\"\r\n\r\n1\r\n\
         --{BOUNDARY}\r\n\
         Content-Disposition: form-data; name=\"name\"\r\n\r\nabortpkg\r\n\
         --{BOUNDARY}\r\n\
         Content-Disposition: form-data; name=\"version\"\r\n\r\n1.0\r\n\
         --{BOUNDARY}\r\n\
         Content-Disposition: form-data; name=\"content\"; filename=\"abortpkg-1.0-py3-none-any.whl\"\r\n\
         Content-Type: application/octet-stream\r\n\r\n"
    );
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("tcp connect");
    let headers = format!(
        "POST /pypi/pypi-hosted/ HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Authorization: Bearer {token}\r\n\
         Content-Type: multipart/form-data; boundary={BOUNDARY}\r\n\
         Content-Length: {declared_len}\r\n\r\n"
    );
    stream.write_all(headers.as_bytes()).unwrap();
    stream.write_all(partial_prefix.as_bytes()).unwrap();
    stream.write_all(&vec![0x5Au8; 16 * 1024]).unwrap();
    stream.flush().unwrap();
    // Wait briefly so the server opens the staging file and writes chunks, then drop socket.
    std::thread::sleep(std::time::Duration::from_millis(150));
    let _ = stream.shutdown(Shutdown::Both);
    drop(stream);

    // Wait briefly for server connection teardown and RAII drop cleanup.
    let mut cleaned = false;
    for _ in 0..40 {
        let count = std::fs::read_dir(&deployment.staging)
            .map(|entries| entries.count())
            .unwrap_or(0);
        if count == 0 {
            cleaned = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        cleaned,
        "aborted PyPI upload left orphan files in {}",
        deployment.staging.display()
    );

    // Neither rejected nor aborted project was published.
    let index = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/simple/",
        &token,
        &[],
        None,
    );
    assert_eq!(index.status, 200);
    assert!(!text_of(&index).contains("metapkg"), "{}", text_of(&index));
    assert!(!text_of(&index).contains("abortpkg"), "{}", text_of(&index));

    // A subsequent valid wheel (24 KiB) still succeeds cleanly.
    let ok_wheel = support::a_big_wheel("okpkg", "1.0", None, 24 * 1024);
    let ok_hash = the_sha256(&ok_wheel);
    let ok = upload(
        dir,
        port,
        "pypi-hosted",
        &token,
        the_upload(
            "okpkg",
            "1.0",
            "okpkg-1.0-py3-none-any.whl",
            &ok_wheel,
            &ok_hash,
        ),
    );
    assert_eq!(ok.status, 200, "{}", text_of(&ok));
}

/// HSP-346 (AC1/AC2): a real failure between phase 1 (distribution published in
/// Dgraph) and phase 2 (project index snapshot commit) triggers clean
/// compensation so no orphan distribution remains in Dgraph, and a subsequent
/// upload succeeds cleanly.
#[test]
fn phase2_failure_compensates_cleanly_in_dgraph_and_allows_subsequent_upload() {
    use hodei_catalog::{CatalogError, CatalogReader};

    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let dir = deployment.directory.path();

    let wheel = support::a_big_wheel("comppkg", "1.0", None, 4096);
    let hash = the_sha256(&wheel);

    // Quota fits the wheel in phase 1 (leaving 64 bytes), so phase 2 fails
    // closed with 413 when persisting the ~300-byte project index document.
    let quota_limit = (wheel.len() + 64).to_string();
    let mut service =
        deployment.start(&[("HODEI_QUOTA__MAX_STORED_BYTES_PER_ACCOUNT", &quota_limit)]);
    let port = service.port;

    let failed = upload(
        dir,
        port,
        "pypi-hosted",
        &token,
        the_upload(
            "comppkg",
            "1.0",
            "comppkg-1.0-py3-none-any.whl",
            &wheel,
            &hash,
        ),
    );
    assert_eq!(
        failed.status,
        413,
        "phase-2 quota refusal must fail closed: {}",
        text_of(&failed)
    );

    // Neither project index nor distribution is exposed over HTTP.
    assert_eq!(
        call(
            dir,
            port,
            "GET",
            "/pypi/pypi-hosted/simple/comppkg/",
            &token,
            &[],
            None,
        )
        .status,
        404
    );
    assert_eq!(
        call(
            dir,
            port,
            "GET",
            "/pypi/pypi-hosted/files/comppkg/comppkg-1.0-py3-none-any.whl",
            &token,
            &[],
            None,
        )
        .status,
        404
    );

    // Verify directly against real Dgraph that the phase-1 asset was cleanly rolled back.
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    rt.block_on(async {
        let tenant = deployment.graph.as_ref().expect("real Dgraph tenant");
        let store = tenant.catalog_store().await;
        let asset = store
            .asset(
                FIRST_ACCOUNT,
                "pypi-hosted",
                "comppkg/comppkg-1.0-py3-none-any.whl",
            )
            .await;
        assert!(
            matches!(asset, Err(CatalogError::Missing { .. })),
            "Dgraph must not retain an orphan distribution after phase-2 rollback: {asset:?}"
        );
    });

    support::stop(&mut service);

    // Restart over the same Dgraph namespace with normal quota: upload succeeds cleanly.
    let mut service = deployment.start(&[]);
    let port = service.port;
    let ok = upload(
        dir,
        port,
        "pypi-hosted",
        &token,
        the_upload(
            "comppkg",
            "1.0",
            "comppkg-1.0-py3-none-any.whl",
            &wheel,
            &hash,
        ),
    );
    assert_eq!(ok.status, 200, "{}", text_of(&ok));
    assert_eq!(json_of(&ok)["changed"], json!(true));

    let into = dir.join("comppkg-recovered.whl");
    let dl = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/files/comppkg/comppkg-1.0-py3-none-any.whl",
        &token,
        &[],
        Some(&into),
    );
    assert_eq!(dl.status, 200);
    assert_eq!(std::fs::read(&into).expect("downloaded wheel"), wheel);
    support::stop(&mut service);
}

/// HSP-346 (AC1/AC2): when phase 1 already committed a distribution in real
/// Dgraph without a project index entry (simulating a crash or failed rollback),
/// retrying with a different digest fails closed (409) without overwriting,
/// while retrying with the exact same digest recovers idempotently (200).
#[test]
fn phase1_orphan_in_dgraph_recovers_idempotently_for_same_digest_and_rejects_different_digest() {
    use hodei_catalog::{CatalogReader, CatalogWriter, PackageCoordinates, Publication};
    use hodei_evidence::domain::content::ContentDigest;
    use hodei_hub::blob::{BlobStore, CommitExpectation, FileBlobStore};

    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let dir = deployment.directory.path();

    let wheel_a = support::a_wheel("recoverpkg", "1.0", None);
    let wheel_b = support::a_big_wheel("recoverpkg", "1.0", None, 2048);
    let hash_a = the_sha256(&wheel_a);
    let hash_b = the_sha256(&wheel_b);
    assert_ne!(hash_a, hash_b);
    let digest_a = ContentDigest::of_bytes(&wheel_a);

    // Seed an orphan phase-1 distribution directly into CAS + real Dgraph (without index),
    // simulating a crash right between phase 1 and phase 2.
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    rt.block_on(async {
        let blob_store = FileBlobStore::new(&deployment.cas).expect("cas store");
        let mut session = blob_store.begin().await.expect("begin blob");
        session.append(&wheel_a).await.expect("append blob");
        session
            .commit(CommitExpectation {
                digest: digest_a.clone(),
                length: wheel_a.len() as u64,
            })
            .await
            .expect("commit blob");

        let tenant = deployment.graph.as_ref().expect("real Dgraph tenant");
        let catalog = tenant.catalog_store().await;
        catalog
            .publish(
                FIRST_ACCOUNT,
                Publication {
                    repository: "pypi-hosted".to_string(),
                    asset_path: "recoverpkg/recoverpkg-1.0-py3-none-any.whl".to_string(),
                    coordinates: PackageCoordinates {
                        package_name: "recoverpkg/recoverpkg-1.0-py3-none-any.whl".to_string(),
                        package_version: "1.0".to_string(),
                    },
                    digest: digest_a.clone(),
                    size_bytes: wheel_a.len() as u64,
                    tags: Vec::new(),
                    actor: "hrn:hodei:iam::acme:User/alice".to_string(),
                    correlation_id: "hsp346-seed-pypi-orphan".to_string(),
                    overwrite: false,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .expect("seed orphan phase-1 distribution in Dgraph");
    });

    let mut service = deployment.start(&[]);
    let port = service.port;

    // Project index does not exist yet.
    assert_eq!(
        call(
            dir,
            port,
            "GET",
            "/pypi/pypi-hosted/simple/recoverpkg/",
            &token,
            &[],
            None,
        )
        .status,
        404
    );

    // 1. Retry with DIFFERENT digest must fail closed with 409 without overwriting.
    let rejected = upload(
        dir,
        port,
        "pypi-hosted",
        &token,
        the_upload(
            "recoverpkg",
            "1.0",
            "recoverpkg-1.0-py3-none-any.whl",
            &wheel_b,
            &hash_b,
        ),
    );
    assert_eq!(
        rejected.status,
        409,
        "different-digest retry must fail closed: {}",
        text_of(&rejected)
    );
    assert_eq!(
        call(
            dir,
            port,
            "GET",
            "/pypi/pypi-hosted/simple/recoverpkg/",
            &token,
            &[],
            None,
        )
        .status,
        404
    );
    rt.block_on(async {
        let tenant = deployment.graph.as_ref().expect("real Dgraph tenant");
        let catalog = tenant.catalog_store().await;
        let stored = catalog
            .asset(
                FIRST_ACCOUNT,
                "pypi-hosted",
                "recoverpkg/recoverpkg-1.0-py3-none-any.whl",
            )
            .await
            .expect("orphan distribution must remain untouched");
        assert_eq!(stored.digest, digest_a);
    });

    // 2. Retry with EXACT SAME digest recovers idempotently -> 200 OK, changed: true.
    let recovered = upload(
        dir,
        port,
        "pypi-hosted",
        &token,
        the_upload(
            "recoverpkg",
            "1.0",
            "recoverpkg-1.0-py3-none-any.whl",
            &wheel_a,
            &hash_a,
        ),
    );
    assert_eq!(
        recovered.status,
        200,
        "same-digest retry must recover idempotently: {}",
        text_of(&recovered)
    );
    assert_eq!(json_of(&recovered)["changed"], json!(true));

    // Simple index and distribution download both verify against wheel_a.
    let page = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/simple/recoverpkg/",
        &token,
        &[("accept", "application/vnd.pypi.simple.v1+json")],
        None,
    );
    assert_eq!(page.status, 200, "{}", text_of(&page));
    assert_eq!(
        json_of(&page)["files"][0]["hashes"]["sha256"],
        json!(hash_a)
    );

    let into = dir.join("recoverpkg.whl");
    let dl = call(
        dir,
        port,
        "GET",
        "/pypi/pypi-hosted/files/recoverpkg/recoverpkg-1.0-py3-none-any.whl",
        &token,
        &[],
        Some(&into),
    );
    assert_eq!(dl.status, 200);
    assert_eq!(std::fs::read(&into).expect("downloaded wheel"), wheel_a);

    // 3. After full publication, uploading different bytes still fails closed with 409.
    let conflict_after = upload(
        dir,
        port,
        "pypi-hosted",
        &token,
        the_upload(
            "recoverpkg",
            "1.0",
            "recoverpkg-1.0-py3-none-any.whl",
            &wheel_b,
            &hash_b,
        ),
    );
    assert_eq!(conflict_after.status, 409);

    support::stop(&mut service);
}

/// Concurrent PyPI uploads for the exact same distribution (both identical
/// bytes and competing different bytes) against real Dgraph remain strictly
/// consistent:
/// - Identical-digest concurrent uploads all return 200 (exactly one
///   `changed: true`, the rest `changed: false`), without deleting or
///   corrupting the wheel.
/// - Competing different-digest uploads yield one 200 and one 409, and the
///   downloaded wheel's sha256 strictly matches the project index.
#[test]
fn concurrent_same_wheel_upload_is_consistent_and_idempotent_in_dgraph() {
    use std::sync::{Arc, Barrier};

    let deployment = Deployment::new();
    deployment.seed_pypi(&[("pypi-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path().to_path_buf();

    // 1. Four concurrent uploads of the exact same wheel.
    let wheel = support::a_wheel("racewheel", "1.0", None);
    let hash = the_sha256(&wheel);
    let body = the_upload(
        "racewheel",
        "1.0",
        "racewheel-1.0-py3-none-any.whl",
        &wheel,
        &hash,
    );
    let barrier = Arc::new(Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let dir = dir.clone();
            let token = token.clone();
            let body = body.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                upload(&dir, port, "pypi-hosted", &token, body)
            })
        })
        .collect();
    let responses: Vec<_> = handles
        .into_iter()
        .map(|h| h.join().expect("uploader thread"))
        .collect();
    for resp in &responses {
        assert_eq!(
            resp.status,
            200,
            "identical-digest concurrent PyPI uploads must succeed idempotently: {}",
            text_of(resp)
        );
    }
    let changed_true = responses
        .iter()
        .filter(|resp| json_of(resp)["changed"] == json!(true))
        .count();
    assert_eq!(
        changed_true, 1,
        "exactly one concurrent PyPI upload should report changed=true"
    );

    let page = call(
        &dir,
        port,
        "GET",
        "/pypi/pypi-hosted/simple/racewheel/",
        &token,
        &[("accept", "application/vnd.pypi.simple.v1+json")],
        None,
    );
    assert_eq!(page.status, 200, "{}", text_of(&page));
    assert_eq!(json_of(&page)["files"][0]["hashes"]["sha256"], json!(hash));

    let into = dir.join("racewheel.whl");
    let dl = call(
        &dir,
        port,
        "GET",
        "/pypi/pypi-hosted/files/racewheel/racewheel-1.0-py3-none-any.whl",
        &token,
        &[],
        Some(&into),
    );
    assert_eq!(dl.status, 200);
    assert_eq!(std::fs::read(&into).expect("downloaded wheel"), wheel);

    // 2. Two concurrent uploads for the same filename with DIFFERENT contents.
    let wheel_a = support::a_wheel("conflictwheel", "1.0", None);
    let wheel_b = support::a_big_wheel("conflictwheel", "1.0", None, 2048);
    let hash_a = the_sha256(&wheel_a);
    let hash_b = the_sha256(&wheel_b);
    assert_ne!(hash_a, hash_b);
    let body_a = the_upload(
        "conflictwheel",
        "1.0",
        "conflictwheel-1.0-py3-none-any.whl",
        &wheel_a,
        &hash_a,
    );
    let body_b = the_upload(
        "conflictwheel",
        "1.0",
        "conflictwheel-1.0-py3-none-any.whl",
        &wheel_b,
        &hash_b,
    );
    let barrier2 = Arc::new(Barrier::new(2));
    let h1 = {
        let dir = dir.clone();
        let token = token.clone();
        let barrier = Arc::clone(&barrier2);
        std::thread::spawn(move || {
            barrier.wait();
            upload(&dir, port, "pypi-hosted", &token, body_a).status
        })
    };
    let h2 = {
        let dir = dir.clone();
        let token = token.clone();
        let barrier = Arc::clone(&barrier2);
        std::thread::spawn(move || {
            barrier.wait();
            upload(&dir, port, "pypi-hosted", &token, body_b).status
        })
    };
    let mut pair_statuses = vec![h1.join().unwrap(), h2.join().unwrap()];
    pair_statuses.sort_unstable();
    assert_eq!(pair_statuses, vec![200, 409]);

    // Index sha256 MUST strictly match the downloaded wheel bytes.
    let page = call(
        &dir,
        port,
        "GET",
        "/pypi/pypi-hosted/simple/conflictwheel/",
        &token,
        &[("accept", "application/vnd.pypi.simple.v1+json")],
        None,
    );
    assert_eq!(page.status, 200, "{}", text_of(&page));
    let announced_sha = json_of(&page)["files"][0]["hashes"]["sha256"]
        .as_str()
        .expect("announced sha256")
        .to_string();
    let into2 = dir.join("conflictwheel.whl");
    let dl2 = call(
        &dir,
        port,
        "GET",
        "/pypi/pypi-hosted/files/conflictwheel/conflictwheel-1.0-py3-none-any.whl",
        &token,
        &[],
        Some(&into2),
    );
    assert_eq!(dl2.status, 200);
    let downloaded = std::fs::read(&into2).expect("downloaded wheel");
    assert_eq!(
        the_sha256(&downloaded),
        announced_sha,
        "downloaded wheel sha256 must strictly match project index"
    );

    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// The real client: an isolated `pip` against the direct proxy.
// ---------------------------------------------------------------------------

/// The first line `pip` prints for `--version`, or why it is absent.
fn pip_version() -> Result<String, String> {
    match Command::new("pip").arg("--version").output() {
        Ok(output) if output.status.success() => Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_string()),
        Ok(output) => Err(format!("`pip --version` exited with {}", output.status)),
        Err(error) => Err(format!("`pip` is not runnable: {error}")),
    }
}

/// An accreditation whose client is absent is not a green: it is recorded
/// as `NOT_RUN` and it fails, unless the run accepts the `NOT_RUN`
/// explicitly. A capacity that was never exercised is not promoted.
fn require_pip(case_id: &str, title: &str) {
    if let Err(reason) = pip_version() {
        let line = format!("NOT_RUN: {case_id}: {reason}");
        support::lab::record_registry_lab(
            support::lab::LabCase::new(case_id, title).not_run(&line),
        );
        println!("{line}");
        assert!(
            std::env::var("HODEI_ALLOW_NOT_RUN").as_deref() == Ok("1"),
            "{line} (set HODEI_ALLOW_NOT_RUN=1 to accept the NOT_RUN)"
        );
    }
}

/// The result of a `pip` run.
struct PipRun {
    /// Whether `pip` finished successfully.
    ok: bool,
    /// What it said, through stdout and stderr.
    output: String,
}

/// An isolated `pip` client: its own `HOME`, its own cache and its netrc.
///
/// The credential travels in the netrc, never in argv, and the cache is
/// the client's own: what `pip` decides, it decides on what this surface
/// says, not on something another run left behind.
struct PipClient {
    /// The client's `HOME`.
    home: PathBuf,
    /// The client's cache (`PIP_CACHE_DIR`).
    cache: PathBuf,
    /// The netrc with the credential.
    netrc: PathBuf,
}

impl PipClient {
    /// A client whose world is `root`'s: an empty `HOME`, an empty cache
    /// and a netrc with the credential of the run.
    fn new(root: &Path, name: &str, token: &str) -> Self {
        let home = root.join(format!("pip-home-{name}"));
        std::fs::create_dir_all(&home).expect("the home of pip");
        let cache = root.join(format!("pip-cache-{name}"));
        std::fs::create_dir_all(&cache).expect("the cache of pip");
        let netrc = root.join(format!("pip-netrc-{name}"));
        // The credential is the password: the PyPI surface accepts the
        // basic authentication of `pip`, and the user is informative.
        std::fs::write(
            &netrc,
            format!("machine 127.0.0.1 login alice password {token}\n"),
        )
        .expect("the netrc is written");
        // A file with a credential is only read by whoever writes it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&netrc, std::fs::Permissions::from_mode(0o600))
                .expect("the netrc is private");
        }
        Self { home, cache, netrc }
    }

    /// Downloads a project through the given index into `dest`.
    fn download(&self, index: &str, dest: &Path, project: &str) -> PipRun {
        let output = Command::new("pip")
            .args(["download", "--no-deps", "--disable-pip-version-check"])
            .args(["--no-input", "--index-url", index])
            .arg("--dest")
            .arg(dest)
            .arg(project)
            // The netrc says who it is, and nobody else's configuration
            // takes part: the run is its own world.
            .env("HOME", &self.home)
            .env("NETRC", &self.netrc)
            .env("PIP_CONFIG_FILE", "/dev/null")
            .env("PIP_CACHE_DIR", &self.cache)
            .env("PIP_NO_INPUT", "1")
            .output()
            .expect("pip runs");
        PipRun {
            ok: output.status.success(),
            output: format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        }
    }
}

/// The wheels of the laboratory project, with their hashes.
///
/// Version `1.0` is the one `pip` has to choose: `2.0` is yanked and
/// `3.0` asks for a Python the interpreter is not.
fn the_three_wheels() -> (Vec<u8>, Vec<u8>, Vec<u8>, String, String, String) {
    let one = support::a_wheel("labpkg", "1.0", Some(">=3.9"));
    let two = support::a_wheel("labpkg", "2.0", Some(">=3.9"));
    let three = support::a_wheel("labpkg", "3.0", Some(">=4.0"));
    let (hash_one, hash_two, hash_three) = (the_sha256(&one), the_sha256(&two), the_sha256(&three));
    (one, two, three, hash_one, hash_two, hash_three)
}

/// The project page of an upstream, with the three distributions.
///
/// The URLs point to the **upstream**: the proxy rewrites them to its own
/// surface or the client would go there and the case would say so.
fn the_three_wheels_page(port: u16, hashes: [&str; 3]) -> Value {
    let name = |version: &str| format!("labpkg-{version}-py3-none-any.whl");
    json!({
        "meta": {"api-version": "1.0"},
        "name": "labpkg",
        "files": [
            {
                "filename": name("1.0"),
                "url": format!("http://127.0.0.1:{port}/packages/{}", name("1.0")),
                "hashes": {"sha256": hashes[0]},
                "requires-python": ">=3.9",
                "yanked": false,
            },
            {
                "filename": name("2.0"),
                "url": format!("http://127.0.0.1:{port}/packages/{}", name("2.0")),
                "hashes": {"sha256": hashes[1]},
                "requires-python": ">=3.9",
                "yanked": "the wheel was broken",
            },
            {
                "filename": name("3.0"),
                "url": format!("http://127.0.0.1:{port}/packages/{}", name("3.0")),
                "hashes": {"sha256": hashes[2]},
                "requires-python": ">=4.0",
                "yanked": false,
            },
        ],
    })
}

/// HSP-357 AC1/AC2: a real `pip` downloads a wheel through the Simple API
/// of the **direct proxy** (no group in between), with an isolated client
/// cache, honoring hashes, `requires-python` and *yanked*; and a second
/// download with an **empty client cache** and the **upstream blocked**
/// (the port no longer accepts connections) is served from the proxy's
/// cache: the upstream is not asked again.
#[test]
fn pip_downloads_a_wheel_through_the_proxy_and_its_cache_serves_when_the_upstream_dies() {
    const CASE: &str = "hsp357-pip-download-through-the-proxy-and-its-cache";
    const TITLE: &str = "pip descarga por la Simple API del proxy directo y la cache del proxy sirve con el upstream caido";
    require_pip(CASE, TITLE);
    support::lab::describe_registry_lab(
        "PyPI proxy con cliente pip real — informe",
        &[
            "- **Ni upstream público real.** Lo que se ha ejecutado habla con un upstream local de laboratorio y con un `pip` real del sistema; no se ha hablado con `pypi.org`, y este informe no dice nada de él.",
            "- **Ni la escritura de un cliente en el proxy.** El proxy no admite publicaciones (`405`), y lo que `pip` hace aquí es descargar.",
        ],
    );
    let version = pip_version().expect("the pip version");

    let deployment = Deployment::new();
    let (one, two, three, hash_one, hash_two, hash_three) = the_three_wheels();
    let upstream = start_upstream_on(|port| {
        let page = the_three_wheels_page(
            port,
            [hash_one.as_str(), hash_two.as_str(), hash_three.as_str()],
        );
        let document = serde_json::to_vec(&page).expect("the page");
        let mut pages: Pages = HashMap::new();
        pages.insert("/simple/labpkg".to_string(), (document.clone(), document));
        for (version, wheel) in [
            ("1.0", one.clone()),
            ("2.0", two.clone()),
            ("3.0", three.clone()),
        ] {
            let path = format!("/packages/labpkg-{version}-py3-none-any.whl");
            pages.insert(path, (wheel.clone(), wheel));
        }
        pages
    });
    let port = upstream.port;

    deployment.seed_pypi_proxies(&[(
        "pypi-central",
        json!({
            "upstream": {
                "id": "central",
                "url": format!("http://127.0.0.1:{port}/simple/"),
                "scopes": ["/"],
                "max_bytes": 4 * 1024 * 1024,
            },
        }),
    )]);
    let allowed = format!("127.0.0.1:{port};private;http");
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let service_port = service.port;
    let dir = deployment.directory.path();

    // The index the proxy serves is ours: the identity of the project, the
    // hashes it announced and its links point to this surface.
    let index = call(
        dir,
        service_port,
        "GET",
        "/pypi/pypi-central/simple/labpkg/",
        &token,
        &[(
            "accept",
            "application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html;q=0.1",
        )],
        None,
    );
    assert_eq!(index.status, 200, "{}", text_of(&index));
    let document = json_of(&index);
    assert_eq!(document["name"], json!("labpkg"));
    let files = document["files"].as_array().expect("the files");
    assert_eq!(files.len(), 3, "{document}");
    for (file, hash, requires_python, yanked) in [
        (&files[0], &hash_one, ">=3.9", json!(false)),
        (&files[1], &hash_two, ">=3.9", json!("the wheel was broken")),
        (&files[2], &hash_three, ">=4.0", json!(false)),
    ] {
        assert_eq!(file["hashes"]["sha256"], json!(hash));
        assert_eq!(file["requires-python"], json!(requires_python));
        assert_eq!(file["yanked"], yanked);
        let url = file["url"].as_str().expect("the url");
        assert!(
            url.contains("/pypi/pypi-central/files/labpkg/"),
            "the link is not ours: {url}"
        );
    }

    // The first download: a real `pip`, its own empty cache, the proxy's
    // index. The version it gets is `1.0`: the yanked one and the one that
    // asks for another Python are not for it, and it says so by choosing.
    let client = PipClient::new(dir, "first", &token);
    let index_url = format!("http://127.0.0.1:{service_port}/pypi/pypi-central/simple/");
    let dest = dir.join("downloads-first");
    std::fs::create_dir_all(&dest).expect("the download directory");
    let first = client.download(&index_url, &dest, "labpkg");
    // The command the report shows: the client and its version, and the
    // index it talked to. The credential traveled in the netrc, never here.
    let shown = format!(
        "{} download --no-deps --disable-pip-version-check \
         --no-input --index-url {index_url} --dest <dir> labpkg",
        version.split(" from ").next().unwrap_or("pip")
    );
    assert!(
        first.ok,
        "pip download through the proxy failed:\n{}",
        first.output
    );
    let downloaded = dest.join("labpkg-1.0-py3-none-any.whl");
    assert_eq!(
        std::fs::read(&downloaded).expect("the downloaded wheel"),
        one,
        "the wheel pip got is not the one the upstream published"
    );
    // The upstream received one request per path: the page once, the wheel
    // once, and the yanked and foreign-Python wheels never.
    assert_eq!(upstream.asked_for("/simple/labpkg"), 1);
    assert_eq!(
        upstream.asked_for("/packages/labpkg-1.0-py3-none-any.whl"),
        1
    );
    assert_eq!(
        upstream.asked_for("/packages/labpkg-2.0-py3-none-any.whl"),
        0,
        "pip asked for the yanked wheel"
    );
    assert_eq!(
        upstream.asked_for("/packages/labpkg-3.0-py3-none-any.whl"),
        0,
        "pip asked for the wheel that needs another Python"
    );

    // The upstream goes away: the port no longer accepts connections.
    upstream.block();

    // The second download, with an **empty client cache** and the upstream
    // gone: the proxy's cache answers, and the client notices nothing.
    let again = PipClient::new(dir, "offline", &token);
    let dest = dir.join("downloads-offline");
    std::fs::create_dir_all(&dest).expect("the download directory");
    let second = again.download(&index_url, &dest, "labpkg");
    assert!(
        second.ok,
        "pip download with the upstream blocked failed:\n{}",
        second.output
    );
    let downloaded = dest.join("labpkg-1.0-py3-none-any.whl");
    assert_eq!(
        std::fs::read(&downloaded).expect("the cached wheel"),
        one,
        "the wheel that came from the proxy cache is not the same one"
    );
    assert_eq!(
        upstream.asked_for("/simple/labpkg"),
        1,
        "the upstream was asked again with the proxy cache warm"
    );
    assert_eq!(
        upstream.asked_for("/packages/labpkg-1.0-py3-none-any.whl"),
        1,
        "the wheel was fetched again with the upstream gone"
    );

    println!("VERSION hsp357: {version}");
    println!("HSP357 endpoint: http://127.0.0.1:{service_port}/pypi/pypi-central/simple/");
    println!("HSP357 wheel sha256: {hash_one}");
    support::lab::record_registry_lab(
        support::lab::LabCase::new(CASE, TITLE)
            .command(&shown)
            .origin(&format!(
                "http://127.0.0.1:{service_port}/pypi/pypi-central/simple/"
            ))
            .sha256(&hash_one)
            .passed(),
    );
}

/// HSP-357 AC2: the proxy **fails closed** when the content the upstream
/// serves is not what the upstream's own index promised: the digest does
/// not match, nothing is served, and the real `pip` says so with its own
/// error. A client never receives what the index did not vouch for.
#[test]
fn pip_fails_natively_when_the_proxy_cannot_serve_what_its_index_promises() {
    const CASE: &str = "hsp357-pip-fails-on-tampered-upstream-content";
    const TITLE: &str = "pip falla con error nativo cuando el contenido del upstream no es el que su indice promete";
    require_pip(CASE, TITLE);
    support::lab::describe_registry_lab(
        "PyPI proxy con cliente pip real — informe",
        &[
            "- **Ni upstream público real.** Lo que se ha ejecutado habla con un upstream local de laboratorio y con un `pip` real del sistema; no se ha hablado con `pypi.org`, y este informe no dice nada de él.",
            "- **Ni la escritura de un cliente en el proxy.** El proxy no admite publicaciones (`405`), y lo que `pip` hace aquí es descargar.",
        ],
    );
    let version = pip_version().expect("the pip version");

    let deployment = Deployment::new();
    let wheel = support::a_wheel("labpkg", "1.0", Some(">=3.9"));
    let hash = the_sha256(&wheel);
    // The bytes the upstream **serves** are not the bytes its page
    // **announces**: the same length, another content.
    let mut tampered = wheel.clone();
    tampered[..32].copy_from_slice(b"TAMPERED-TAMPERED-TAMPERED-TAMPE");
    assert_ne!(the_sha256(&tampered), hash);
    let upstream = start_upstream_on(|port| {
        let page = serde_json::to_vec(&json!({
            "meta": {"api-version": "1.0"},
            "name": "labpkg",
            "files": [{
                "filename": "labpkg-1.0-py3-none-any.whl",
                "url": format!("http://127.0.0.1:{port}/packages/labpkg-1.0-py3-none-any.whl"),
                "hashes": {"sha256": hash},
                "requires-python": ">=3.9",
                "yanked": false,
            }],
        }))
        .expect("the page");
        let mut pages: Pages = HashMap::new();
        pages.insert("/simple/labpkg".to_string(), (page.clone(), page.clone()));
        pages.insert(
            "/packages/labpkg-1.0-py3-none-any.whl".to_string(),
            (tampered.clone(), tampered.clone()),
        );
        pages
    });
    let port = upstream.port;

    deployment.seed_pypi_proxies(&[(
        "pypi-central",
        json!({
            "upstream": {
                "id": "central",
                "url": format!("http://127.0.0.1:{port}/simple/"),
                "scopes": ["/"],
                "max_bytes": 4 * 1024 * 1024,
            },
        }),
    )]);
    let allowed = format!("127.0.0.1:{port};private;http");
    let token = support::token(FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let service_port = service.port;
    let dir = deployment.directory.path();

    // The client asks for the wheel: what comes back cannot be served,
    // because what arrived is not what the index promised.
    let client = PipClient::new(dir, "tampered", &token);
    let index_url = format!("http://127.0.0.1:{service_port}/pypi/pypi-central/simple/");
    let dest = dir.join("downloads-tampered");
    std::fs::create_dir_all(&dest).expect("the download directory");
    let failed = client.download(&index_url, &dest, "labpkg");
    assert!(
        !failed.ok,
        "pip downloaded content the index did not vouch for:\n{}",
        failed.output
    );
    // The native error names what happened: the proxy refused to serve
    // (`502`), or `pip` itself rejected the bytes against the announced
    // hash. Both are the client saying the download failed.
    let said = failed.output.to_ascii_lowercase();
    assert!(
        said.contains("502") || said.contains("bad gateway") || said.contains("hash"),
        "the refusal is not the client's own error:\n{}",
        failed.output
    );
    // Nothing landed: the tampered wheel was never delivered.
    let delivered: Vec<_> = std::fs::read_dir(&dest)
        .expect("the download directory")
        .flatten()
        .map(|entry| entry.file_name())
        .collect();
    assert!(
        delivered.is_empty(),
        "the tampered distribution was served: {delivered:?}"
    );

    // And the surface itself says so, without any client in between.
    let refused = call(
        dir,
        service_port,
        "GET",
        "/pypi/pypi-central/files/labpkg/labpkg-1.0-py3-none-any.whl",
        &token,
        &[],
        None,
    );
    assert_eq!(
        refused.status,
        502,
        "the proxy served what its index did not promise: {}",
        text_of(&refused)
    );

    let shown = format!(
        "{} download --no-deps --disable-pip-version-check \
         --no-input --index-url {index_url} --dest <dir> labpkg",
        version.split(" from ").next().unwrap_or("pip")
    );
    // The report keeps the error, not the whole traceback: the lines that
    // say what pip itself concluded.
    let excerpt: String = failed
        .output
        .lines()
        .filter(|line| {
            line.starts_with("ERROR")
                || line.contains("502")
                || line.contains("RetryError")
                || line.contains("Max retries exceeded")
        })
        .take(6)
        .collect::<Vec<_>>()
        .join("\n");
    println!("HSP357 pip native error:\n{excerpt}");
    support::lab::record_registry_lab(
        support::lab::LabCase::new(CASE, TITLE)
            .command(&shown)
            .origin(&format!(
                "http://127.0.0.1:{service_port}/pypi/pypi-central/simple/"
            ))
            .sha256(&hash)
            .refused(excerpt),
    );
}

/// The pages of an upstream: the JSON one and the HTML one.
type Pages = HashMap<String, (Vec<u8>, Vec<u8>)>;

/// A laboratory upstream: answers what is asked of it, by path.
struct Upstream {
    /// The port it listens on.
    port: u16,
    /// How many requests it has served, by path.
    asked: Arc<std::sync::Mutex<HashMap<String, usize>>>,
    /// Whether the upstream has been taken down: the accept loop sees it
    /// and closes the port, the way an upstream that is gone does.
    blocked: Arc<AtomicBool>,
}

impl Upstream {
    /// How many times that path has been requested.
    fn asked_for(&self, path: &str) -> usize {
        self.asked
            .lock()
            .expect("the counter of the upstream")
            .get(path)
            .copied()
            .unwrap_or(0)
    }

    /// **Cuts the upstream off**: the port stops accepting connections.
    ///
    /// This is not the same as failing: a failing upstream still receives
    /// the request and answers with an error, and the counter grows. A
    /// blocked upstream is gone, and the counter stays where it was.
    /// That is what lets a case tell "the proxy cache answered" from
    /// "the upstream answered".
    fn block(&self) {
        self.blocked.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            // The connection wakes the accept loop: it sees the block and
            // closes the port.
            let _ = TcpStream::connect(("127.0.0.1", self.port));
            std::thread::sleep(Duration::from_millis(20));
            if TcpStream::connect(("127.0.0.1", self.port)).is_err() {
                return;
            }
        }
        panic!("the upstream did not stop accepting connections");
    }
}

/// An upstream that comes up on a free port and serves the given pages.
///
/// Each page has two forms: the JSON one and the HTML one. The upstream
/// answers with the JSON one when the request asks for JSON, and with the
/// HTML one when not: this way it can be seen that what comes out of the surface is
/// always the republished JSON, never the upstream's HTML.
fn start_upstream_on<F>(pages: F) -> Upstream
where
    F: Fn(u16) -> Pages,
{
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("the upstream binds");
    let port = listener.local_addr().expect("the address").port();
    let asked: Arc<std::sync::Mutex<HashMap<String, usize>>> =
        Arc::new(std::sync::Mutex::new(HashMap::new()));
    let counter = Arc::clone(&asked);
    let served = Arc::new(std::sync::Mutex::new(pages(port)));
    let blocked = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&blocked);
    std::thread::spawn(move || {
        loop {
            if flag.load(Ordering::SeqCst) {
                break;
            }
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let counter = Arc::clone(&counter);
            let served = Arc::clone(&served);
            std::thread::spawn(move || {
                let mut buffer = [0u8; 4096];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_ascii_lowercase();
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                *counter
                    .lock()
                    .expect("the counter of the upstream")
                    .entry(path.clone())
                    .or_insert(0) += 1;
                let wants_json = request.contains("application/vnd.pypi.simple.v1+json");
                let pages = served.lock().expect("the pages");
                let (json, html) = pages
                    .get(&path)
                    .cloned()
                    .unwrap_or_else(|| (b"not found".to_vec(), b"not found".to_vec()));
                let body = if wants_json { json } else { html };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
                let _ = stream.shutdown(Shutdown::Both);
            });
        }
    });
    Upstream {
        port,
        asked,
        blocked,
    }
}
