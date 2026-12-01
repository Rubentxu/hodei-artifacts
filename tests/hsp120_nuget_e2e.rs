//! The NuGet v3 of HSP-120, at the HTTP level.
//!
//! What is tested: the service index with absolute addresses, the `PUT`
//! publication of the nupkg, the flat container assembled in NuGet order, the
//! registration leaf, the immutability of the version, the authority of the
//! nuspec over the URL, the normalization of identities and the rejection of what
//! the protocol cannot do. The proxy and its cache survive without network,
//! byte for byte: a rewritten nupkg would stop matching its `contentHash`.
//!
//! The real client (`dotnet`) is tested in its own file for the hosted mode;
//! here the protocol is spoken the way the client would speak it, and the
//! accreditation of the **direct v3 proxy** with the real client lives at the
//! end of the file: a `dotnet restore` produced by the SDK itself, served by
//! the proxy from a v3 fixture upstream, a second restore with the client
//! cache empty and the upstream disconnected, the refusal of client writes,
//! and the fail-closed verdict when the upstream offers a package whose bytes
//! do not match the digest it declares.

mod support;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha512};
use support::lab::{
    self, Doc, Expectation, LabCase, Scope, describe_registry_lab, run_registry_lab_case,
};
use support::{Answer, Curl, Deployment};

#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

static CALLS: AtomicUsize = AtomicUsize::new(0);

fn next(name: &str) -> std::path::PathBuf {
    let n = CALLS.fetch_add(1, Ordering::Relaxed);
    std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{n}"))
}

/// A request to the service with a bearer token.
fn call(port: u16, method: &str, path: &str, token: &str, body: Option<&[u8]>) -> Answer {
    let sent = body.map(|bytes| {
        let target = next("sent");
        std::fs::write(&target, bytes).expect("the body is written");
        target
    });
    let into = next("answer");
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if sent.is_some() {
        headers.push(("content-type", "application/octet-stream"));
    }
    Curl::call_with_headers(
        port,
        method,
        path,
        token,
        sent.as_deref(),
        &headers,
        Some(&into),
    )
    .run()
}

/// The push exactly as `dotnet nuget push` does it: the credential travels
/// in `X-NuGet-ApiKey`, not in the bearer. Here the bearer is garbage on
/// purpose: if the protocol header did not count, this would fail.
fn push_with_api_key(
    port: u16,
    repository: &str,
    api_key: &str,
    id: &str,
    version: &str,
    nupkg: &[u8],
) -> Answer {
    let sent = next("sent");
    std::fs::write(&sent, nupkg).expect("the package is written");
    let into = next("answer");
    Curl::call_with_headers(
        port,
        "PUT",
        &format!("/nuget/{repository}/package/{id}/{version}"),
        "not-a-token",
        Some(&sent),
        &[
            ("content-type", "application/octet-stream"),
            ("x-nuget-apikey", api_key),
        ],
        Some(&into),
    )
    .run()
}

fn text_of(answer: &Answer) -> String {
    String::from_utf8_lossy(&answer.body).into_owned()
}

/// The canonical nuspec of a package: id and version declared inside.
fn nuspec(id: &str, version: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://schemas.microsoft.com/packaging/2013/05/nuspec.xsd">
  <metadata>
    <id>{id}</id>
    <version>{version}</version>
    <authors>Hodei</authors>
    <description>a package for the protocol</description>
  </metadata>
</package>"#
    )
}

/// A test nupkg: the nuspec and a filler dll, in a zip. At the
/// HTTP level the server only reads the nuspec; the real client unpacks
/// the rest in its own test.
fn nupkg(id: &str, version: &str) -> Vec<u8> {
    nupkg_declaring(id, version)
}

/// A nupkg whose inner identity differs on purpose from the URL.
fn nupkg_declaring(nuspec_id: &str, nuspec_version: &str) -> Vec<u8> {
    nupkg_declaring_tagged(nuspec_id, nuspec_version, "")
}

/// The same one, with a tag that changes the bytes without changing the
/// identity: used to talk about immutability.
fn nupkg_declaring_tagged(nuspec_id: &str, nuspec_version: &str, tag: &str) -> Vec<u8> {
    use std::io::Write;
    let entry_id = nuspec_id;
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut entries: Vec<(String, String)> = vec![
        (
            format!("{entry_id}.nuspec"),
            nuspec(nuspec_id, nuspec_version),
        ),
        (
            format!("lib/net8.0/{entry_id}.dll"),
            "a fake dll".to_string(),
        ),
    ];
    if !tag.is_empty() {
        entries.push(("package/tags.txt".to_string(), tag.to_string()));
    }
    for (name, body) in entries {
        writer.start_file(name, options).expect("the entry opens");
        writer
            .write_all(body.as_bytes())
            .expect("the entry is written");
    }
    writer.finish().expect("the zip closes").into_inner()
}

#[test]
fn the_service_index_points_at_the_operations_the_client_needs() {
    let deployment = Deployment::new();
    deployment.seed_nuget(&[("nuget-hosted", Value::Null)]);
    let token = support::token(support::FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;

    for path in ["/nuget/nuget-hosted/v3/index.json", "/nuget/nuget-hosted"] {
        let answer = call(port, "GET", path, &token, None);
        assert_eq!(answer.status, 200, "{path}: {}", text_of(&answer));
        let body: Value = serde_json::from_slice(&answer.body).expect("json");
        assert_eq!(body["version"], "3.0.0");
        let types: Vec<&str> = body["resources"]
            .as_array()
            .expect("resources")
            .iter()
            .map(|resource| resource["@type"].as_str().expect("a type"))
            .collect();
        for needed in [
            "PackageBaseAddress/3.0.0",
            "RegistrationsBaseUrl/3.6.0",
            "PackagePublish/2.0.0",
        ] {
            assert!(
                types.contains(&needed),
                "{needed} is not declared: {types:?}"
            );
        }
        // The addresses are absolute through the host that asked: the
        // client guesses neither the scheme nor the port.
        let base = body["resources"][1]["@id"].as_str().expect("an id");
        assert!(
            base.starts_with(&format!("http://127.0.0.1:{port}/nuget/nuget-hosted/")),
            "the flat container address is not absolute on this host: {base}"
        );
    }

    // The service index is anonymous: `dotnet nuget push` loads it
    // without credentials before using the API key. The document
    // reveals nothing about the catalog; the feed content remains protected.
    let anonymous = call(port, "GET", "/nuget/nuget-hosted/v3/index.json", "", None);
    assert_eq!(anonymous.status, 200, "{}", text_of(&anonymous));
    let anonymous_content = call(
        port,
        "GET",
        "/nuget/nuget-hosted/flatcontainer/sample.one/1.0.0/sample.one.nupkg",
        "",
        None,
    );
    assert_eq!(
        anonymous_content.status,
        401,
        "{}",
        text_of(&anonymous_content)
    );

    // A repository of another format is not a nuget feed.
    let other_format = call(port, "GET", "/nuget/registry/v3/index.json", &token, None);
    assert_eq!(other_format.status, 404, "{}", text_of(&other_format));
}

/// The push **exactly as the real client does it**: `PUT` to the
/// publish address without id or version in the URL, with the nupkg
/// inside a `multipart/form-data` and the key in `X-NuGet-ApiKey`.
fn push_as_form(
    port: u16,
    repository: &str,
    api_key: &str,
    filename: &str,
    nupkg: &[u8],
) -> Answer {
    let mut body = Vec::new();
    body.extend_from_slice(
        b"--bnd-7ca4\r\nContent-Disposition: form-data; name=\"description\"\r\n\r\nignored\r\n",
    );
    body.extend_from_slice(
        b"--bnd-7ca4\r\nContent-Disposition: form-data; name=\"package\"; filename=\"",
    );
    body.extend_from_slice(filename.as_bytes());
    body.extend_from_slice(b"\"\r\nContent-Type: application/octet-stream\r\n\r\n");
    body.extend_from_slice(nupkg);
    body.extend_from_slice(b"\r\n--bnd-7ca4--\r\n");
    let sent = next("sent");
    std::fs::write(&sent, &body).expect("the form is written");
    let into = next("answer");
    Curl::call_with_headers(
        port,
        "PUT",
        &format!("/nuget/{repository}/package/"),
        "not-a-token",
        Some(&sent),
        &[
            (
                "content-type",
                r#"multipart/form-data; boundary="bnd-7ca4""#,
            ),
            ("x-nuget-apikey", api_key),
        ],
        Some(&into),
    )
    .run()
}

#[test]
fn the_real_client_push_shape_is_a_multipart_form_to_the_publish_address() {
    let deployment = Deployment::new();
    deployment.seed_nuget(&[("nuget-form", serde_json::Value::Null)]);
    let token = support::token(support::FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;

    let bytes = nupkg("Sample.Form", "1.0.0");
    let pushed = push_as_form(
        port,
        "nuget-form",
        &token,
        "sample.form.1.0.0.nupkg",
        &bytes,
    );
    assert_eq!(pushed.status, 201, "{}", text_of(&pushed));

    // The package lives under the identity of the nuspec, not of the URL: the
    // form URL promised nothing.
    let served = call(
        port,
        "GET",
        "/nuget/nuget-form/flatcontainer/sample.form/1.0.0/sample.form.nupkg",
        &token,
        None,
    );
    assert_eq!(served.status, 200, "{}", text_of(&served));
    assert_eq!(served.body, bytes, "el formulario reescribio el paquete");

    // The version list and the registration know it too.
    let versions = call(
        port,
        "GET",
        "/nuget/nuget-form/flatcontainer/sample.form/index.json",
        &token,
        None,
    );
    assert_eq!(versions.status, 200, "{}", text_of(&versions));
    let body: Value = serde_json::from_slice(&versions.body).expect("json");
    assert_eq!(body["versions"][0], "1.0.0");
}

#[test]
fn a_package_is_pushed_and_served_through_the_flat_container() {
    let deployment = Deployment::new();
    deployment.seed_nuget(&[("nuget-hosted", Value::Null)]);
    let token = support::token(support::FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;

    // The push speaks like dotnet: the key in X-NuGet-ApiKey. The URL goes
    // in the form the client writes (mixed case), and the server
    // normalizes it: NuGet is case-insensitive by contract.
    let bytes = nupkg("Sample.Lib", "1.0.0");
    let answer = push_with_api_key(port, "nuget-hosted", &token, "Sample.Lib", "1.0.0", &bytes);
    assert_eq!(answer.status, 201, "{}", text_of(&answer));

    // The version list, at the canonical address.
    let list = call(
        port,
        "GET",
        "/nuget/nuget-hosted/flatcontainer/sample.lib/index.json",
        &token,
        None,
    );
    assert_eq!(list.status, 200, "{}", text_of(&list));
    let body: Value = serde_json::from_slice(&list.body).expect("json");
    assert_eq!(body["count"], 1);
    assert_eq!(body["versions"][0], "1.0.0");

    // The nupkg, byte for byte: the hash the client computes is that of the
    // package it uploaded.
    let served = call(
        port,
        "GET",
        "/nuget/nuget-hosted/flatcontainer/sample.lib/1.0.0/sample.lib.nupkg",
        &token,
        None,
    );
    assert_eq!(served.status, 200, "{}", text_of(&served));
    assert_eq!(served.body, bytes, "el hosted reescribe el nupkg");

    // HEAD gives the size without a body.
    let head = call(
        port,
        "HEAD",
        "/nuget/nuget-hosted/flatcontainer/sample.lib/1.0.0/sample.lib.nupkg",
        &token,
        None,
    );
    assert_eq!(head.status, 200);
    assert!(
        head.body.is_empty(),
        "HEAD devolvio {} bytes: {:?}\ncabeceras: {}",
        head.body.len(),
        String::from_utf8_lossy(&head.body),
        head.headers
    );

    // The registration leaf points to the flat container with the normalized
    // identity.
    let leaf = call(
        port,
        "GET",
        "/nuget/nuget-hosted/registrations/sample.lib/index.json",
        &token,
        None,
    );
    assert_eq!(leaf.status, 200, "{}", text_of(&leaf));
    let body: Value = serde_json::from_slice(&leaf.body).expect("json");
    assert_eq!(
        body["items"][0]["packageContent"],
        "flatcontainer/sample.lib/1.0.0/sample.lib.nupkg"
    );

    // The non-normalized path names nothing: it is grammar, not an alias.
    let mixed = call(
        port,
        "GET",
        "/nuget/nuget-hosted/flatcontainer/Sample.Lib/index.json",
        &token,
        None,
    );
    assert_eq!(mixed.status, 404, "{}", text_of(&mixed));
}

#[test]
fn the_nuspec_is_the_authority_and_a_version_is_for_always() {
    let deployment = Deployment::new();
    deployment.seed_nuget(&[("nuget-hosted", Value::Null)]);
    let token = support::token(support::FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;

    // The URL promises a version that the nuspec does not declare: the nuspec
    // wins, and the publication is rejected with the reason.
    let lying = nupkg_declaring("Sample.Lib", "2.0.0");
    let answer = push_with_api_key(port, "nuget-hosted", &token, "Sample.Lib", "1.0.0", &lying);
    assert_eq!(answer.status, 400, "{}", text_of(&answer));
    assert!(
        text_of(&answer).contains("2.0.0"),
        "el motivo no cita al nuspec"
    );

    // The same with the id.
    let lying = nupkg_declaring("Other.Lib", "1.0.0");
    let answer = push_with_api_key(port, "nuget-hosted", &token, "Sample.Lib", "1.0.0", &lying);
    assert_eq!(answer.status, 400, "{}", text_of(&answer));

    // A body that is not a usable nupkg is rejected too.
    let answer = call(
        port,
        "PUT",
        "/nuget/nuget-hosted/package/Sample.Lib/1.0.0",
        &token,
        Some(b"this is not a zip"),
    );
    assert_eq!(answer.status, 400, "{}", text_of(&answer));

    // Publish for real...
    let bytes = nupkg("Sample.Lib", "1.0.0");
    let answer = push_with_api_key(port, "nuget-hosted", &token, "Sample.Lib", "1.0.0", &bytes);
    assert_eq!(answer.status, 201, "{}", text_of(&answer));

    // ...the same package again is the echo of an interrupted
    // publication: there is nothing to rewrite.
    let answer = push_with_api_key(port, "nuget-hosted", &token, "Sample.Lib", "1.0.0", &bytes);
    assert_eq!(answer.status, 201, "{}", text_of(&answer));

    // ...other bytes for the same version are immutability: 409.
    let changed = nupkg_declaring_tagged("Sample.Lib", "1.0.0", "second");
    let answer = push_with_api_key(
        port,
        "nuget-hosted",
        &token,
        "Sample.Lib",
        "1.0.0",
        &changed,
    );
    assert_eq!(answer.status, 409, "{}", text_of(&answer));
    assert!(text_of(&answer).contains("immutable"));

    // The version declared with zeros and a build tag is
    // normalized: `01.0.0+b` is `1.0.0`, which already exists. Same digest,
    // echo; different, conflict.
    let answer = push_with_api_key(
        port,
        "nuget-hosted",
        &token,
        "Sample.Lib",
        "01.0.0+build.7",
        &bytes,
    );
    assert_eq!(answer.status, 201, "{}", text_of(&answer));
    let list = call(
        port,
        "GET",
        "/nuget/nuget-hosted/flatcontainer/sample.lib/index.json",
        &token,
        None,
    );
    let body: Value = serde_json::from_slice(&list.body).expect("json");
    assert_eq!(body["count"], 1, "la forma cruda creo una version paralela");
}

#[test]
fn versions_sort_by_the_nuget_rules() {
    let deployment = Deployment::new();
    deployment.seed_nuget(&[("nuget-hosted", Value::Null)]);
    let token = support::token(support::FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;

    for (id, version) in [
        ("Sample.Lib", "1.10.0"),
        ("Sample.Lib", "1.2.0"),
        ("Sample.Lib", "1.2.0-beta.2"),
        ("Sample.Lib", "1.2.0-beta.10"),
        ("Sample.Lib", "1.2.3.4"),
    ] {
        let bytes = nupkg(id, version);
        let answer = push_with_api_key(port, "nuget-hosted", &token, id, version, &bytes);
        assert_eq!(answer.status, 201, "{version}: {}", text_of(&answer));
    }

    let list = call(
        port,
        "GET",
        "/nuget/nuget-hosted/flatcontainer/sample.lib/index.json",
        &token,
        None,
    );
    let body: Value = serde_json::from_slice(&list.body).expect("json");
    let versions: Vec<&str> = body["versions"]
        .as_array()
        .expect("versions")
        .iter()
        .map(|entry| entry.as_str().expect("a version"))
        .collect();
    assert_eq!(
        versions,
        [
            "1.2.0-beta.2",
            "1.2.0-beta.10",
            "1.2.0",
            "1.2.3.4",
            "1.10.0",
        ],
        "los previos van antes que su base, y 1.2.3.4 antes que 1.10.0"
    );

    // The registration leaf says the latest, and each version points to its
    // flat container with the normalized identity of the mixed-case push.
    let leaf = call(
        port,
        "GET",
        "/nuget/nuget-hosted/registrations/sample.lib/index.json",
        &token,
        None,
    );
    let body: Value = serde_json::from_slice(&leaf.body).expect("json");
    assert_eq!(body["version"], "1.10.0");
}

#[test]
fn the_protocol_says_no_to_what_it_does_not_know() {
    let deployment = Deployment::new();
    deployment.seed_nuget(&[("nuget-hosted", Value::Null)]);
    deployment.seed_nuget_proxies(&[(
        "nuget-central",
        json!({"upstream": {"id": "lab", "url": "http://127.0.0.1:1/", "scopes": ["/"], "max_bytes": 4096}}),
    )]);
    deployment.seed_nuget(&[("member", Value::Null)]);
    deployment.seed_nuget_group("nuget-group", &["member"]);
    let token = support::token(support::FIRST_ACCOUNT, "alice");
    let service = deployment.start(&[]);
    let port = service.port;

    // A method that the protocol does not have for these routes.
    let post = call(
        port,
        "POST",
        "/nuget/nuget-hosted/flatcontainer/sample.lib/index.json",
        &token,
        Some(b""),
    );
    assert_eq!(post.status, 405, "{}", text_of(&post));
    let delete = call(
        port,
        "DELETE",
        "/nuget/nuget-hosted/package/Sample.Lib/1.0.0",
        &token,
        None,
    );
    assert_eq!(delete.status, 405, "{}", text_of(&delete));

    // The flat container is not published by hand: only the Publish endpoint.
    let put_flat = call(
        port,
        "PUT",
        "/nuget/nuget-hosted/flatcontainer/sample.lib/1.0.0/sample.lib.nupkg",
        &token,
        Some(&nupkg("Sample.Lib", "1.0.0")),
    );
    assert_eq!(put_flat.status, 405, "{}", text_of(&put_flat));

    // Paths that are not NuGet v3, not even with path tricks.
    for hostile in [
        "/nuget/nuget-hosted/random/stuff",
        "/nuget/nuget-hosted/flatcontainer/sample.lib/1.0.0/other.nupkg",
        "/nuget/nuget-hosted/../../etc/passwd",
        "/nuget/nuget-hosted/registrations/Sample.Lib/index.json",
        "/nuget/nuget-hosted/search?q=sample",
    ] {
        let answer = call(port, "GET", hostile, &token, None);
        assert_eq!(answer.status, 404, "{hostile}: {}", text_of(&answer));
    }

    // A proxy does not accept publication: it is not a hosted under another name.
    let push_into_proxy = push_with_api_key(
        port,
        "nuget-central",
        &token,
        "Sample.Lib",
        "1.0.0",
        &nupkg("Sample.Lib", "1.0.0"),
    );
    assert_eq!(push_into_proxy.status, 405, "{}", text_of(&push_into_proxy));

    // A nuget group does not accept client writes (PUT to publish returns 405),
    // and reading a missing package from an empty group returns 404.
    let push_into_group = push_with_api_key(
        port,
        "nuget-group",
        &token,
        "Sample.Lib",
        "1.0.0",
        &nupkg("Sample.Lib", "1.0.0"),
    );
    assert_eq!(push_into_group.status, 405, "{}", text_of(&push_into_group));
    let group = call(
        port,
        "GET",
        "/nuget/nuget-group/flatcontainer/sample.lib/index.json",
        &token,
        None,
    );
    assert_eq!(group.status, 404, "{}", text_of(&group));

    // A repository of another format is not a feed, and is not served as
    // Raw by equivalence: it does not exist for this surface.
    let other_format = call(port, "GET", "/nuget/registry/v3/index.json", &token, None);
    assert_eq!(other_format.status, 404, "{}", text_of(&other_format));
}

/// A truly fake NuGet upstream: it serves whatever is put on a
/// path and counts every request.
struct Upstream {
    port: u16,
    asked: Arc<Mutex<HashMap<String, usize>>>,
}

impl Upstream {
    fn asked_for(&self, path: &str) -> usize {
        self.asked
            .lock()
            .expect("the counter of the upstream")
            .get(path)
            .copied()
            .unwrap_or(0)
    }

    fn total(&self) -> usize {
        self.asked.lock().expect("the counter").values().sum()
    }
}

fn start_upstream(id: &str, version: &str, nupkg: Vec<u8>) -> Upstream {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("the upstream binds");
    let port = listener.local_addr().expect("the address").port();
    let asked: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut pages: HashMap<String, Vec<u8>> = HashMap::new();
    pages.insert(
        format!("/flatcontainer/{id}/index.json"),
        json!({ "count": 1, "versions": [ version ] })
            .to_string()
            .into_bytes(),
    );
    pages.insert(format!("/flatcontainer/{id}/{version}/{id}.nupkg"), nupkg);
    let pages = Arc::new(pages);
    let counter = Arc::clone(&asked);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let counter = Arc::clone(&counter);
            let pages = Arc::clone(&pages);
            std::thread::spawn(move || {
                let mut buffer = [0u8; 8192];
                let mut read = String::new();
                loop {
                    match stream.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => {
                            read.push_str(String::from_utf8_lossy(&buffer[..n]).as_ref());
                            if read.contains("\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => return,
                    }
                }
                let Some(first) = read
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                else {
                    return;
                };
                let path = first.to_string();
                *counter
                    .lock()
                    .expect("the counter")
                    .entry(path.clone())
                    .or_default() += 1;
                let answer = match pages.get(&path) {
                    Some(body) => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes()
                    .into_iter()
                    .chain(body.clone())
                    .collect::<Vec<u8>>(),
                    None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                };
                let _ = stream.write_all(&answer);
                let _ = stream.flush();
            });
        }
    });
    Upstream { port, asked }
}

#[test]
fn the_proxy_caches_the_package_and_survives_without_network() {
    let bytes = nupkg("Proxied.Lib", "1.0.0");
    let upstream = start_upstream("proxied.lib", "1.0.0", bytes.clone());

    let deployment = Deployment::new();
    deployment.seed_nuget_proxies(&[(
        "nuget-lab",
        json!({
            "upstream": {
                "id": "lab",
                "url": format!("http://127.0.0.1:{}/", upstream.port),
                "scopes": ["/"],
                "max_bytes": 65536,
            },
        }),
    )]);
    let token = support::token(support::FIRST_ACCOUNT, "alice");
    let allowed = format!("127.0.0.1:{};private;http", upstream.port);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    let nupkg_path = "/nuget/nuget-lab/flatcontainer/proxied.lib/1.0.0/proxied.lib.nupkg";
    let first = call(port, "GET", nupkg_path, &token, None);
    assert_eq!(first.status, 200, "{}", text_of(&first));
    assert_eq!(first.body, bytes, "el proxy reescribe el nupkg");
    assert_eq!(first.header("x-hodei-cache").as_deref(), Some("miss"));

    // The second time it does not go out: the cache serves the same bytes, and the
    // registration's contentHash keeps matching.
    let second = call(port, "GET", nupkg_path, &token, None);
    assert_eq!(second.status, 200, "{}", text_of(&second));
    assert_eq!(second.body, bytes);
    assert_eq!(second.header("x-hodei-cache").as_deref(), Some("hit"));
    assert_eq!(
        upstream.asked_for("/flatcontainer/proxied.lib/1.0.0/proxied.lib.nupkg"),
        1
    );

    // The version list, like the package: through the protocol
    // path and exactly as the upstream said it.
    let list = call(
        port,
        "GET",
        "/nuget/nuget-lab/flatcontainer/proxied.lib/index.json",
        &token,
        None,
    );
    assert_eq!(list.status, 200, "{}", text_of(&list));
    let body: Value = serde_json::from_slice(&list.body).expect("json");
    assert_eq!(body["versions"][0], "1.0.0");

    let before = upstream.total();
    support::stop(&mut service);

    // Without network, what is cached keeps being served; what was not cached is
    // a 503 that says so.
    let mut service = deployment.start(&[
        ("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str()),
        ("HODEI_PROXY__OFFLINE", "true"),
    ]);
    let port = service.port;
    let offline = call(port, "GET", nupkg_path, &token, None);
    assert_eq!(offline.status, 200, "{}", text_of(&offline));
    assert_eq!(offline.body, bytes);
    assert_eq!(offline.header("x-hodei-cache").as_deref(), Some("offline"));
    let unknown = call(
        port,
        "GET",
        "/nuget/nuget-lab/flatcontainer/proxied.lib/9.9.9/proxied.lib.nupkg",
        &token,
        None,
    );
    assert_eq!(unknown.status, 503, "{}", text_of(&unknown));
    support::stop(&mut service);
    assert_eq!(upstream.total(), before, "offline toco la red");
}

// ---------------------------------------------------------------------------
// The accreditation of the direct v3 proxy with the real client (`dotnet`).
//
// A package produced by the SDK itself travels a fake v3 upstream (service
// index, flat container and registration) through the proxy, in a client
// whose cache, home and NuGet source are all its own: NuGet.config declares
// the proxy as the only source in the world. The second restore starts with
// an empty client cache and a closed upstream port, so the proxy cache is
// the only thing that can answer. Client writes are refused, and a package
// whose bytes do not match the digest the upstream declares is withheld
// before it can reach the client.
//
// The outcome of every case is written, with command, client version, digest,
// state and endpoint, into the report of this suite.
// ---------------------------------------------------------------------------

const PROXY_REPO: &str = "nuget-proxy";
const PACKAGE_ID: &str = "Proxied.Pkg";
const PACKAGE_VERSION: &str = "1.0.0";
const PACKAGE_LOW: &str = "proxied.pkg";

/// The cases a complete accreditation run executes. A run that does not
/// reach one of them leaves it `NOT_RUN` in the report, and the report is
/// never green with a `NOT_RUN` in it.
const THE_DOTNET_CASES: &[(&str, &str)] = &[
    (
        "ac1-dotnet-restores-a-proxied-package-through-the-direct-v3-proxy",
        "the real dotnet client restores a fixture package through the direct v3 proxy: service index, flat container and registration, and the bytes in the client cache are the bytes the fixture packed",
    ),
    (
        "ac1-a-second-restore-with-empty-client-cache-is-served-by-the-proxy-cache",
        "with the client cache empty and the upstream port closed, the second restore succeeds from the proxy cache and the upstream sees nothing",
    ),
    (
        "ac2-client-writes-to-the-proxy-are-refused",
        "dotnet nuget push against the proxy source fails natively: the proxy is not an upload endpoint",
    ),
    (
        "ac2-a-manipulated-package-fails-closed-and-installs-nothing",
        "a nupkg whose bytes do not match the digest the upstream declares is withheld by the proxy, dotnet restore fails natively and the client cache installs nothing",
    ),
];

/// The `dotnet` binary: the `DOTNET` variable first, then the PATH, then
/// the local installation of the official script.
fn require_dotnet() -> PathBuf {
    if let Some(found) = std::env::var_os("DOTNET")
        .map(PathBuf::from)
        .filter(|path| path.exists())
    {
        return found;
    }
    if let Some(paths) = std::env::var_os("PATH")
        && let Some(found) = std::env::split_paths(&paths)
            .map(|directory| directory.join("dotnet"))
            .find(|candidate| candidate.exists())
    {
        return found;
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).expect("a HOME");
    let installed = home.join(".local/share/dotnet/dotnet");
    assert!(
        installed.exists(),
        "the .NET SDK is not installed: the real-client accreditation needs `dotnet` in the PATH, at {}, or named by DOTNET",
        installed.display()
    );
    installed
}

/// The version the client reports, as the report records it.
fn dotnet_version(dotnet: &Path) -> String {
    let output = Command::new(dotnet)
        .arg("--version")
        .env("DOTNET_NOLOGO", "1")
        .output()
        .expect("dotnet runs");
    assert!(
        output.status.success(),
        "dotnet --version failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The `contentHash` of a registration entry: base64 of the SHA512 of the
/// nupkg, exactly as the NuGet protocol writes it.
fn content_hash_of(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(Sha512::digest(bytes))
}

/// The client's home: every state of the client lives inside the deployment.
struct DotnetClient {
    dotnet: PathBuf,
    root: PathBuf,
}

impl DotnetClient {
    /// `dotnet <args...>` in the given directory, with the isolated
    /// environment: an own HOME, an own CLI home and an own package cache.
    /// Nothing of the real HOME is read or written.
    fn run(&self, work: &Path, args: &[&str]) -> Output {
        let output = self.try_run(work, args);
        assert!(
            output.status.success(),
            "dotnet {}: stdout: {}\nstderr: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    /// The same, without demanding success: the refusal cases read the
    /// outcome and decide.
    fn try_run(&self, work: &Path, args: &[&str]) -> Output {
        Command::new(&self.dotnet)
            .current_dir(work)
            .env("HOME", &self.root)
            .env("DOTNET_CLI_HOME", &self.root)
            .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
            .env("DOTNET_SKIP_FIRST_TIME_EXPERIENCE", "1")
            .env("DOTNET_NOLOGO", "1")
            // No daemons inheriting descriptors: MSBuild nodes and
            // VBCSCompiler outliving the child hold on to the pipe of the
            // step's output, and the gate transcript never sees the EOF.
            .env("DOTNET_CLI_DO_NOT_USE_MSBUILD_SERVER", "1")
            .env("MSBUILDDISABLENODEREUSE", "1")
            .env("UseSharedCompilation", "false")
            // The client's package cache, in here: an accreditation that
            // could find the package in the operator's cache would prove
            // nothing about the proxy.
            .env("NUGET_PACKAGES", self.root.join("packages"))
            .args(args)
            .output()
            .expect("dotnet runs")
    }

    /// The nupkg in the client cache of a restored version.
    fn cached_nupkg(&self) -> PathBuf {
        self.root
            .join("packages")
            .join(PACKAGE_LOW)
            .join(PACKAGE_VERSION)
            .join(format!("{PACKAGE_LOW}.{PACKAGE_VERSION}.nupkg"))
    }

    /// A fresh console project that references the fixture package, with
    /// the proxy as the only source in the world. A fresh client root is a
    /// virgin client: empty package cache, empty http cache, empty home.
    fn restore_project(&self, port: u16, repository: &str, token: &str) {
        let consumer = self.root.join("consumer");
        std::fs::create_dir_all(&consumer).expect("the consumer directory");
        write_only_the_proxy(&consumer, port, repository, token);
        self.run(&consumer, &["new", "console", "-n", "Consumer", "--force"]);
        let csproj = consumer.join("Consumer").join("Consumer.csproj");
        let edited = std::fs::read_to_string(&csproj)
            .expect("the consumer csproj")
            .replace(
                "</Project>",
                &format!(
                    "  <ItemGroup>\n    <PackageReference Include=\"{PACKAGE_ID}\" Version=\"{PACKAGE_VERSION}\" />\n  </ItemGroup>\n</Project>"
                ),
            );
        std::fs::write(&csproj, edited).expect("the consumer csproj is rewritten");
        // The restore takes the config from the parent: copy it into the project.
        write_only_the_proxy(&consumer.join("Consumer"), port, repository, token);
    }

    /// A fresh classlib packed by the SDK: the fixture package bytes a real
    /// toolchain produces, not a handcrafted zip.
    fn pack_the_fixture(&self) -> Vec<u8> {
        let proj = self.root.join("src");
        std::fs::create_dir_all(&proj).expect("the project directory");
        self.run(&proj, &["new", "classlib", "-n", "Fixture", "--force"]);
        let csproj = proj.join("Fixture").join("Fixture.csproj");
        let edited = std::fs::read_to_string(&csproj)
            .expect("the csproj")
            .replace(
                "</PropertyGroup>",
                &format!(
                    "    <PackageId>{PACKAGE_ID}</PackageId>\n    <Version>{PACKAGE_VERSION}</Version>\n    <Authors>Hodei</Authors>\n  </PropertyGroup>"
                ),
            );
        std::fs::write(&csproj, edited).expect("the csproj is rewritten");
        self.run(
            &proj.join("Fixture"),
            &["pack", "-c", "Release", "-p:UseSharedCompilation=false"],
        );
        let found: Vec<PathBuf> = std::fs::read_dir(proj.join("Fixture").join("bin/Release"))
            .expect("the pack output")
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|why| why == "nupkg"))
            .collect();
        assert_eq!(found.len(), 1, "pack did not leave exactly one nupkg");
        std::fs::read(&found[0]).expect("the packed nupkg")
    }
}

/// The NuGet.config that makes the proxy **the only source in the world**:
/// `<clear/>` is the proof that what the client downloaded came from Hodei
/// and not from any other feed. The credentials travel as Basic
/// `user:key`, with the key as the password.
fn write_only_the_proxy(directory: &Path, port: u16, repository: &str, token: &str) {
    std::fs::write(
        directory.join("NuGet.config"),
        format!(
            r#"<configuration>
  <packageSources>
    <clear />
    <add key="hodei" value="http://127.0.0.1:{port}/nuget/{repository}/v3/index.json" allowInsecureConnections="true" />
  </packageSources>
  <packageSourceCredentials>
    <hodei>
      <add key="Username" value="hodei" />
      <add key="ClearTextPassword" value="{token}" />
    </hodei>
  </packageSourceCredentials>
</configuration>
"#
        ),
    )
    .expect("the nuget config");
}

/// The fake v3 upstream of the accreditation: a service index with absolute
/// addresses, a flat container and a registration page whose `contentHash`
/// is the hash of the delivered bytes, in the shape the protocol asks for.
///
/// `declared_nupkg_sha256` overrides what the upstream **declares** for the
/// nupkg (`X-Checksum-Sha256`): the tamper case declares the digest of the
/// honest bytes and delivers other ones. The metadata documents always
/// declare their own honest digest, so that a demanding policy only
/// trips on what was really manipulated.
fn install_the_v3_fixture(
    upstream: &lab::Upstream,
    nupkg: &[u8],
    declared_nupkg_sha256: Option<&str>,
) {
    let base = format!("http://127.0.0.1:{}/", upstream.port());
    let with_digest = |path: &str, body: Vec<u8>| {
        let hex = sha256_hex(&body);
        upstream.put_doc(path, Doc::new(&body).with_declared_sha256(&hex));
    };

    let index = json!({
        "version": "3.0.0",
        "resources": [
            {"@id": format!("{base}flatcontainer/"), "@type": "PackageBaseAddress/3.0.0"},
            {"@id": format!("{base}registrations/"), "@type": "RegistrationsBaseUrl/3.6.0"},
        ],
    });
    with_digest("v3/index.json", index.to_string().into_bytes());

    let versions = json!({"count": 1, "versions": [PACKAGE_VERSION]});
    with_digest(
        &format!("flatcontainer/{PACKAGE_LOW}/index.json"),
        versions.to_string().into_bytes(),
    );

    let nupkg_path = format!(
        "flatcontainer/{PACKAGE_LOW}/{PACKAGE_VERSION}/{PACKAGE_LOW}.{PACKAGE_VERSION}.nupkg"
    );
    let mut nupkg_doc = Doc::new(nupkg);
    let declared = declared_nupkg_sha256.map_or_else(|| sha256_hex(nupkg), str::to_string);
    nupkg_doc = nupkg_doc.with_declared_sha256(&declared);
    upstream.put_doc(&nupkg_path, nupkg_doc);

    // The package content is named relative to the feed: whatever the client
    // resolves it against, the download address of a v3 source is the flat
    // container the proxy advertises, and the identity travels in the
    // catalog entry with the hash of the delivered bytes.
    let registration = json!({
        "@id": format!("{base}registrations/{PACKAGE_LOW}/index.json"),
        "count": 1,
        "commitId": "fixture-0000",
        "items": [{
            "@id": format!("{base}registrations/{PACKAGE_LOW}/{PACKAGE_VERSION}.json"),
            "lower": PACKAGE_VERSION,
            "upper": PACKAGE_VERSION,
            "commitId": "fixture-0000",
            "items": [{
                "catalogEntry": {
                    "id": PACKAGE_ID,
                    "version": PACKAGE_VERSION,
                    "authors": "Hodei",
                    "description": "the fixture package of the proxy accreditation",
                    "listed": true,
                    "packageStatus": "validated",
                    "contentHash": content_hash_of(nupkg),
                },
                "packageContent": format!("flatcontainer/{PACKAGE_LOW}/{PACKAGE_VERSION}/{PACKAGE_LOW}.{PACKAGE_VERSION}.nupkg"),
            }],
        }],
    });
    with_digest(
        &format!("registrations/{PACKAGE_LOW}/index.json"),
        registration.to_string().into_bytes(),
    );
}

/// The proxy configuration of the lab upstream, as a repository setting.
fn proxy_of(upstream: &lab::Upstream, demanding_checksum: bool) -> Value {
    json!({
        "upstream": {
            "id": "fixture",
            "url": format!("http://127.0.0.1:{}/v3/index.json", upstream.port()),
            "scopes": ["/"],
            "max_bytes": 1_048_576,
            "require_checksum": demanding_checksum,
        },
    })
}

/// The lab case runner of the accreditation: declares the complete case
/// list (a case a run does not reach stays `NOT_RUN`) and the limits of
/// what the report certifies.
fn an_accreditation_case(
    case: (&'static str, &'static str),
    expectation: Expectation,
    body: impl FnOnce() -> LabCase,
) {
    describe_registry_lab(
        "Acreditacion del proxy NuGet v3 directo con el cliente real dotnet",
        &[
            "- **Un upstream local, no una distribucion real.** El upstream es el fixture v3 del laboratorio (service index, flat container y registro en `127.0.0.1`); lo acreditado es el camino del proxy directo con un upstream v3, no la red de `api.nuget.org`.",
            "- **El cliente es real.** `dotnet` del SDK oficial crea, empaqueta, restaura y publica; su cache (`NUGET_PACKAGES`), su HOME y su NuGet.config viven dentro del despliegue: la verificacion de bytes y hashes es la del propio cliente, no la del arnes.",
            "- **La integridad exigida al upstream.** El caso de manipulacion exige checksum declarado (`require_checksum`): el upstream entrega bytes que no corresponden al digest que declara, y el proxy debe retenerlos antes de servirlos.",
        ],
    );
    run_registry_lab_case(
        THE_DOTNET_CASES,
        case.0,
        case.1,
        Scope::Product,
        expectation,
        body,
    );
}

/// What a `dotnet` invocation says, for the cause of a refusal.
fn the_output_of(output: &Output) -> String {
    format!(
        "exit: {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The full positive recorrido: pack, restore through the direct proxy,
/// restore again with an empty client cache and the upstream closed, and
/// the refusal of a client write.
#[test]
fn the_real_dotnet_client_restores_through_the_proxy_and_the_cache_serves_the_second_client() {
    let dotnet = require_dotnet();
    let version = dotnet_version(&dotnet);
    let upstream = lab::Upstream::start();
    let deployment = Deployment::new();
    deployment.seed_nuget_proxies(&[(PROXY_REPO, proxy_of(&upstream, false))]);
    let token = support::token(support::FIRST_ACCOUNT, "alice");
    let allowed = format!("127.0.0.1:{};private;http", upstream.port());
    let service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    // The fixture package: packed by the SDK itself, published into the
    // upstream of the lab, never into the proxy.
    let packer = DotnetClient {
        dotnet: dotnet.clone(),
        root: deployment.directory.path().join("dotnet-fixture"),
    };
    let nupkg = packer.pack_the_fixture();
    install_the_v3_fixture(&upstream, &nupkg, None);
    let packed_sha256 = sha256_hex(&nupkg);
    let endpoint = format!("http://127.0.0.1:{port}/nuget/{PROXY_REPO}/v3/index.json");

    // 1. The first restore, through the direct proxy.
    let first = DotnetClient {
        dotnet: dotnet.clone(),
        root: deployment.directory.path().join("dotnet-first"),
    };
    an_accreditation_case(THE_DOTNET_CASES[0], Expectation::Succeeds, || {
        let case = LabCase::new(THE_DOTNET_CASES[0].0, THE_DOTNET_CASES[0].1)
                .command(&format!(
                    "dotnet {version} new console + add PackageReference {PACKAGE_ID}/{PACKAGE_VERSION} + dotnet restore (NuGet.config: {endpoint} as the only source)"
                ))
                .origin(&endpoint);
        let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            first.restore_project(port, PROXY_REPO, &token);
            first.run(&first.root.join("consumer/Consumer"), &["restore"]);
        }));
        if let Err(panic) = output {
            return case.failed(format!("the restore failed: {panic:?}"));
        }
        let cached = first.cached_nupkg();
        if !cached.exists() {
            return case.failed("the client cache holds no restored package");
        }
        let bytes = std::fs::read(&cached).expect("the cached nupkg");
        let sha = sha256_hex(&bytes);
        if sha != packed_sha256 {
            return case.failed(format!(
                "the cached bytes are not the packed ones: {sha} != {packed_sha256}"
            ));
        }
        let fetched = upstream.hits(&format!(
            "flatcontainer/{PACKAGE_LOW}/{PACKAGE_VERSION}/{PACKAGE_LOW}.{PACKAGE_VERSION}.nupkg"
        ));
        if fetched != 1 {
            return case.failed(format!(
                "the proxy fetched the package {fetched} times for one restore"
            ));
        }
        case.sha256(&sha).passed()
    });

    // 2. The second restore: a virgin client, and the upstream port closed.
    //    Only the proxy cache can answer.
    let second = DotnetClient {
        dotnet: dotnet.clone(),
        root: deployment.directory.path().join("dotnet-second"),
    };
    an_accreditation_case(THE_DOTNET_CASES[1], Expectation::Succeeds, || {
        let before = upstream.total();
        upstream.disconnect();
        if upstream.accepts_connections() {
            return LabCase::new(THE_DOTNET_CASES[1].0, THE_DOTNET_CASES[1].1)
                .failed("the upstream port is still open");
        }
        let case = LabCase::new(THE_DOTNET_CASES[1].0, THE_DOTNET_CASES[1].1)
                .command(&format!(
                    "dotnet {version} restore with an empty client cache (fresh HOME, fresh NUGET_PACKAGES) while the upstream port is closed"
                ))
                .origin(&endpoint);
        let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            second.restore_project(port, PROXY_REPO, &token);
            second.run(&second.root.join("consumer/Consumer"), &["restore"]);
        }));
        if let Err(panic) = output {
            return case.failed(format!("the restore failed: {panic:?}"));
        }
        if upstream.total() != before {
            return case.failed(format!(
                "the closed upstream saw {} requests",
                upstream.total() - before
            ));
        }
        let cached = second.cached_nupkg();
        if !cached.exists() {
            return case.failed("the second client cache holds no restored package");
        }
        let bytes = std::fs::read(&cached).expect("the cached nupkg");
        let sha = sha256_hex(&bytes);
        if sha != packed_sha256 {
            return case.failed(format!(
                "the cache-served bytes are not the packed ones: {sha} != {packed_sha256}"
            ));
        }
        case.sha256(&sha).passed()
    });

    // 3. A client write against the proxy source: refused, natively.
    an_accreditation_case(THE_DOTNET_CASES[2], Expectation::Refused, || {
        let case = LabCase::new(THE_DOTNET_CASES[2].0, THE_DOTNET_CASES[2].1)
            .command(&format!(
                "dotnet {version} nuget push <fixture.nupkg> --source hodei against {endpoint}"
            ))
            .origin(&endpoint);
        // The push talks to the source named in the config: the proxy
        // is the only source the client knows.
        write_only_the_proxy(&packer.root.join("src"), port, PROXY_REPO, &token);
        let packed = packer
            .root
            .join("src/Fixture/bin/Release")
            .join(format!("{PACKAGE_ID}.{PACKAGE_VERSION}.nupkg"));
        let output = packer.try_run(
            &packer.root.join("src"),
            &[
                "nuget",
                "push",
                packed.to_str().expect("a path"),
                "--source",
                "hodei",
            ],
        );
        if output.status.success() {
            return case.failed("the proxy accepted a client write");
        }
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if !said.contains("405") {
            return LabCase::new(THE_DOTNET_CASES[2].0, THE_DOTNET_CASES[2].1).failed(format!(
                "the refusal does not name the method: {}",
                the_output_of(&output)
            ));
        }
        case.refused(format!(
            "the client saw the refusal of the proxy: {}",
            the_output_of(&output)
        ))
    });
}

/// The decisive negative: the upstream declares the digest of the honest
/// package and delivers manipulated bytes. The proxy withholds them before
/// serving, the restore fails natively and the client cache installs
/// nothing.
#[test]
fn a_manipulated_package_is_withheld_by_the_proxy_and_the_client_installs_nothing() {
    let dotnet = require_dotnet();
    let version = dotnet_version(&dotnet);
    let upstream = lab::Upstream::start();
    let deployment = Deployment::new();
    deployment.seed_nuget_proxies(&[("nuget-tampered", proxy_of(&upstream, true))]);
    let token = support::token(support::FIRST_ACCOUNT, "alice");
    let allowed = format!("127.0.0.1:{};private;http", upstream.port());
    let service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    let packer = DotnetClient {
        dotnet: dotnet.clone(),
        root: deployment.directory.path().join("dotnet-fixture"),
    };
    let nupkg = packer.pack_the_fixture();
    // The manipulation: the identity stays, the bytes change, and the
    // digest the upstream declares keeps naming the honest package.
    let manipulated = nupkg_declaring_tagged(PACKAGE_ID, PACKAGE_VERSION, "tampered-content");
    assert_ne!(manipulated, nupkg, "the manipulation changed nothing");
    install_the_v3_fixture(&upstream, &manipulated, Some(&sha256_hex(&nupkg)));
    let endpoint = format!("http://127.0.0.1:{port}/nuget/nuget-tampered/v3/index.json");

    let client = DotnetClient {
        dotnet,
        root: deployment.directory.path().join("dotnet-victim"),
    };
    an_accreditation_case(THE_DOTNET_CASES[3], Expectation::Refused, || {
        let case = LabCase::new(THE_DOTNET_CASES[3].0, THE_DOTNET_CASES[3].1)
                .command(&format!(
                    "dotnet {version} restore of {PACKAGE_ID}/{PACKAGE_VERSION} whose delivered bytes do not match the digest the upstream declares (require_checksum on the proxy)"
                ))
                .origin(&endpoint);
        client.restore_project(port, "nuget-tampered", &token);
        let restore = client.try_run(&client.root.join("consumer/Consumer"), &["restore"]);
        if restore.status.success() {
            return case.failed(format!(
                "the restore succeeded with manipulated content:\n{}",
                the_output_of(&restore)
            ));
        }
        let installed = client.cached_nupkg();
        if installed.exists() {
            return case.failed("the manipulated package was installed in the client cache");
        }
        // At the protocol level: the proxy is the one that refuses, and
        // what it withheld is not served afterwards either.
        let refused = call(
            port,
            "GET",
            &format!(
                "/nuget/nuget-tampered/flatcontainer/{PACKAGE_LOW}/{PACKAGE_VERSION}/{PACKAGE_LOW}.{PACKAGE_VERSION}.nupkg"
            ),
            &token,
            None,
        );
        if refused.status != 502 {
            return case.failed(format!(
                "the proxy answered {} to the manipulated package: {}",
                refused.status,
                text_of(&refused)
            ));
        }
        case.refused(format!(
            "the proxy withheld the content (502: {}) and the client saw a native failure:\n{}",
            text_of(&refused),
            the_output_of(&restore)
        ))
    });
}
