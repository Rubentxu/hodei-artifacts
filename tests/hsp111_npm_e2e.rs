//! HSP-111 hosted npm, at the HTTP level, without the `npm` client.
//!
//! What the real client does not make comfortable to test: the codes and the
//! JSON body of each rejection, a repository's scope policy, that
//! a proxy and a group do not accept writes, that each packument change
//! is a new snapshot (another `ETag`) that leaves already published
//! tarballs intact, and that several simultaneous publishes are not lost.

mod support;

use std::path::Path;

use base64::Engine as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha512};
use support::{Answer, Curl, Deployment, FIRST_ACCOUNT};

/// The catalog seeder.
#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

/// A request with an optional JSON body; returns the response and its body.
fn call(
    dir: &Path,
    port: u16,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&Value>,
) -> Answer {
    // A couple of files per request: several tests call at the same time.
    static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let into = dir.join(format!("answer-{n}.bin"));
    let sent = dir.join(format!("request-{n}.json"));
    let sent = body.map(|body| {
        std::fs::write(&sent, serde_json::to_vec(body).expect("the body")).expect("the body file");
        sent
    });
    Curl::call_with_headers(
        port,
        method,
        path,
        token,
        sent.as_deref(),
        &[("content-type", "application/json")],
        Some(&into),
    )
    .run()
}

fn json_of(answer: &Answer) -> Value {
    serde_json::from_slice(&answer.body).unwrap_or_else(|error| {
        panic!(
            "the body is not JSON ({error}): {}",
            String::from_utf8_lossy(&answer.body)
        )
    })
}

/// The body of an `npm publish`: a version and its tarball in base64.
fn publication(name: &str, version: &str, tarball: &[u8]) -> Value {
    let base = name.rsplit('/').next().expect("a base name");
    let file = format!("{name}-{version}.tgz");
    json!({
        "_id": name,
        "name": name,
        "dist-tags": { "latest": version },
        "versions": { version: { "name": name, "version": version, "_id": format!("{name}@{version}") } },
        "_attachments": { file: {
            "content_type": "application/octet-stream",
            "data": base64::engine::general_purpose::STANDARD.encode(tarball),
            "length": tarball.len(),
        } },
        "access": base,
    })
}

fn the_integrity(bytes: &[u8]) -> String {
    format!(
        "sha512-{}",
        base64::engine::general_purpose::STANDARD.encode(Sha512::digest(bytes))
    )
}

#[test]
fn a_publication_is_served_back_with_absolute_tarballs_and_its_integrity() {
    let deployment = Deployment::new();
    deployment.seed_npm(&[("npm-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();
    let tarball = b"not a real tarball, the registry does not open it".to_vec();

    let created = call(
        dir,
        port,
        "PUT",
        "/npm/npm-hosted/@acme%2fwidget",
        &token,
        Some(&publication("@acme/widget", "1.0.0", &tarball)),
    );
    assert_eq!(
        created.status,
        201,
        "{}",
        String::from_utf8_lossy(&created.body)
    );
    assert_eq!(json_of(&created)["ok"], json!(true));

    let packument = call(
        dir,
        port,
        "GET",
        "/npm/npm-hosted/@acme%2fwidget",
        &token,
        None,
    );
    assert_eq!(packument.status, 200);
    let document = json_of(&packument);
    assert_eq!(document["dist-tags"]["latest"], json!("1.0.0"));
    let version = &document["versions"]["1.0.0"];
    assert_eq!(
        version["dist"]["tarball"],
        json!(format!(
            "http://127.0.0.1:{port}/npm/npm-hosted/@acme/widget/-/widget-1.0.0.tgz"
        ))
    );
    assert_eq!(version["dist"]["integrity"], json!(the_integrity(&tarball)));

    let served = call(
        dir,
        port,
        "GET",
        "/npm/npm-hosted/@acme/widget/-/widget-1.0.0.tgz",
        &token,
        None,
    );
    assert_eq!(served.status, 200);
    assert_eq!(served.body, tarball);

    // A HEAD says how much the GET would bring, and a standing condition is a 304.
    let etag = packument.header("etag").expect("the packument has an etag");
    let unchanged = Curl::call_with_headers(
        port,
        "GET",
        "/npm/npm-hosted/@acme%2fwidget",
        &token,
        None,
        &[("if-none-match", etag.as_str())],
        None,
    )
    .run();
    assert_eq!(unchanged.status, 304);

    // npm's service routes.
    assert_eq!(
        call(dir, port, "GET", "/npm/npm-hosted/-/ping", &token, None).status,
        200
    );
    let whoami = call(dir, port, "GET", "/npm/npm-hosted/-/whoami", &token, None);
    assert_eq!(whoami.status, 200);
    assert!(json_of(&whoami)["username"].is_string());
    // The security audit (a POST) is not offered: npm still goes without it
    // and tolerates the 404.
    let audit = call(
        dir,
        port,
        "POST",
        "/npm/npm-hosted/-/npm/v1/security/advisories/bulk",
        &token,
        Some(&json!({})),
    );
    assert_eq!(audit.status, 404);
    assert!(json_of(&audit)["error"].is_string(), "a 404 without JSON");
    // A method that a known route does not allow: 405, also with JSON.
    let post = call(
        dir,
        port,
        "POST",
        "/npm/npm-hosted/widget",
        &token,
        Some(&json!({})),
    );
    assert_eq!(post.status, 405);
    assert!(json_of(&post)["error"].is_string(), "a 405 without JSON");
    support::stop(&mut service);
}

#[test]
fn errors_are_json_and_follow_the_conventions_npm_expects() {
    let deployment = Deployment::new();
    deployment.seed_npm(&[("npm-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();
    let tarball = b"bytes".to_vec();

    // Without a credential: 401 with the challenge and the reason in JSON.
    let anonymous = call(dir, port, "GET", "/npm/npm-hosted/widget", "", None);
    assert_eq!(anonymous.status, 401);
    assert!(
        anonymous
            .header("www-authenticate")
            .is_some_and(|value| value.starts_with("Bearer"))
    );
    assert!(json_of(&anonymous)["error"].is_string());

    // A package that does not exist is a 404 with `error`.
    let missing = call(
        dir,
        port,
        "GET",
        "/npm/npm-hosted/nothing-here",
        &token,
        None,
    );
    assert_eq!(missing.status, 404);
    assert!(json_of(&missing)["error"].is_string());

    // A repository that is not npm is not served through this surface.
    let other = call(dir, port, "GET", "/npm/releases/widget", &token, None);
    assert_eq!(other.status, 404);

    // Overwriting a version is a 403, not a 409: a 409 makes
    // `libnpmpublish` try to merge documents.
    let first = call(
        dir,
        port,
        "PUT",
        "/npm/npm-hosted/widget",
        &token,
        Some(&publication("widget", "1.0.0", &tarball)),
    );
    assert_eq!(first.status, 201);
    let again = call(
        dir,
        port,
        "PUT",
        "/npm/npm-hosted/widget",
        &token,
        Some(&publication("widget", "1.0.0", b"other bytes")),
    );
    assert_eq!(again.status, 403);
    assert!(json_of(&again)["error"].is_string());
    let kept = call(
        dir,
        port,
        "GET",
        "/npm/npm-hosted/widget/-/widget-1.0.0.tgz",
        &token,
        None,
    );
    assert_eq!(kept.body, tarball, "the published bytes were rewritten");

    // A declared integrity that is not the tarball's is rejected.
    let mut lying = publication("widget", "2.0.0", &tarball);
    lying["versions"]["2.0.0"]["dist"] = json!({ "integrity": "sha512-AAAA" });
    let lying = call(
        dir,
        port,
        "PUT",
        "/npm/npm-hosted/widget",
        &token,
        Some(&lying),
    );
    assert_eq!(lying.status, 400);

    // A name that is not an npm name.
    let invalid = call(
        dir,
        port,
        "PUT",
        "/npm/npm-hosted/Not%20A%20Name",
        &token,
        Some(&publication("Not A Name", "1.0.0", &tarball)),
    );
    assert!(matches!(invalid.status, 400 | 404), "{}", invalid.status);
    support::stop(&mut service);
}

#[test]
fn every_packument_change_is_a_new_snapshot_and_published_files_do_not_change() {
    let deployment = Deployment::new();
    deployment.seed_npm(&[("npm-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();
    let old = b"version one".to_vec();

    let packument = |dir: &Path| call(dir, port, "GET", "/npm/npm-hosted/widget", &token, None);
    assert_eq!(
        call(
            dir,
            port,
            "PUT",
            "/npm/npm-hosted/widget",
            &token,
            Some(&publication("widget", "1.0.0", &old))
        )
        .status,
        201
    );
    let first = packument(dir);
    let first_etag = first.header("etag").expect("an etag");
    let first_document = json_of(&first);

    assert_eq!(
        call(
            dir,
            port,
            "PUT",
            "/npm/npm-hosted/widget",
            &token,
            Some(&publication("widget", "1.1.0", b"version two"))
        )
        .status,
        201
    );
    let second = packument(dir);
    let second_etag = second.header("etag").expect("an etag");
    assert_ne!(
        first_etag, second_etag,
        "a publication did not make a new snapshot"
    );
    // The previous version still says the same as before.
    assert_eq!(
        json_of(&second)["versions"]["1.0.0"]["dist"],
        first_document["versions"]["1.0.0"]["dist"]
    );

    // Moving `latest` is another snapshot, and the tarballs are not touched.
    let tags = "/npm/npm-hosted/-/package/widget/dist-tags";
    let moved = call(
        dir,
        port,
        "PUT",
        &format!("{tags}/latest"),
        &token,
        Some(&json!("1.0.0")),
    );
    assert_eq!(
        moved.status,
        200,
        "{}",
        String::from_utf8_lossy(&moved.body)
    );
    let third = packument(dir);
    assert_ne!(second_etag, third.header("etag").expect("an etag"));
    assert_eq!(json_of(&third)["dist-tags"]["latest"], json!("1.0.0"));
    let listed = call(dir, port, "GET", tags, &token, None);
    assert_eq!(json_of(&listed)["latest"], json!("1.0.0"));
    let one = call(dir, port, "GET", &format!("{tags}/latest"), &token, None);
    assert_eq!(json_of(&one), json!("1.0.0"));
    let file = call(
        dir,
        port,
        "GET",
        "/npm/npm-hosted/widget/-/widget-1.0.0.tgz",
        &token,
        None,
    );
    assert_eq!(file.body, old);

    // `latest` is not removed and a tag does not point to a version that does not exist.
    assert_eq!(
        call(dir, port, "DELETE", &format!("{tags}/latest"), &token, None).status,
        400
    );
    assert_eq!(
        call(
            dir,
            port,
            "PUT",
            &format!("{tags}/beta"),
            &token,
            Some(&json!("9.9.9"))
        )
        .status,
        404
    );
    assert_eq!(
        call(
            dir,
            port,
            "PUT",
            &format!("{tags}/beta"),
            &token,
            Some(&json!("1.1.0"))
        )
        .status,
        200
    );
    assert_eq!(
        call(dir, port, "DELETE", &format!("{tags}/beta"), &token, None).status,
        200
    );
    assert_eq!(
        call(dir, port, "DELETE", &format!("{tags}/beta"), &token, None).status,
        404
    );
    support::stop(&mut service);
}

#[test]
fn deprecating_is_allowed_and_unpublishing_is_refused_and_leaves_a_trace() {
    let deployment = Deployment::new();
    deployment.seed_npm(&[("npm-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();
    let bytes = b"bytes".to_vec();
    assert_eq!(
        call(
            dir,
            port,
            "PUT",
            "/npm/npm-hosted/widget",
            &token,
            Some(&publication("widget", "1.0.0", &bytes))
        )
        .status,
        201
    );

    // `npm deprecate`: the full packument with `deprecated` and without attachments.
    let mut document = json_of(&call(
        dir,
        port,
        "GET",
        "/npm/npm-hosted/widget",
        &token,
        None,
    ));
    document["versions"]["1.0.0"]["deprecated"] = json!("use 2.0.0");
    let deprecated = call(
        dir,
        port,
        "PUT",
        "/npm/npm-hosted/widget",
        &token,
        Some(&document),
    );
    assert_eq!(
        deprecated.status,
        200,
        "{}",
        String::from_utf8_lossy(&deprecated.body)
    );
    let after = json_of(&call(
        dir,
        port,
        "GET",
        "/npm/npm-hosted/widget",
        &token,
        None,
    ));
    assert_eq!(after["versions"]["1.0.0"]["deprecated"], json!("use 2.0.0"));

    // Removing the deprecation is also an allowed change.
    let mut document = after.clone();
    document["versions"]["1.0.0"]["deprecated"] = json!("");
    assert_eq!(
        call(
            dir,
            port,
            "PUT",
            "/npm/npm-hosted/widget",
            &token,
            Some(&document)
        )
        .status,
        200
    );

    // `npm unpublish`: remove the version from the document, or delete by `-rev`.
    let mut removed = after.clone();
    removed["versions"] = json!({});
    let refused = call(
        dir,
        port,
        "PUT",
        "/npm/npm-hosted/widget/-rev/1-abc",
        &token,
        Some(&removed),
    );
    assert_eq!(refused.status, 403);
    assert!(
        json_of(&refused)["error"]
            .as_str()
            .is_some_and(|text| text.contains("deprecate"))
    );
    assert_eq!(
        call(
            dir,
            port,
            "PUT",
            "/npm/npm-hosted/widget",
            &token,
            Some(&removed)
        )
        .status,
        403
    );
    assert_eq!(
        call(
            dir,
            port,
            "DELETE",
            "/npm/npm-hosted/widget/-rev/1-abc",
            &token,
            None
        )
        .status,
        403
    );
    assert_eq!(
        call(
            dir,
            port,
            "DELETE",
            "/npm/npm-hosted/widget/-/widget-1.0.0.tgz/-rev/1-abc",
            &token,
            None
        )
        .status,
        403
    );
    let kept = call(
        dir,
        port,
        "GET",
        "/npm/npm-hosted/widget/-/widget-1.0.0.tgz",
        &token,
        None,
    );
    assert_eq!(kept.body, bytes);

    // The attempt stays in the service's audit trail.
    support::stop(&mut service);
    let log = deployment.the_log();
    assert!(
        log.contains("unpublish"),
        "the refused unpublish left no trace in the service log:\n{log}"
    );
}

#[test]
fn a_repository_publishes_only_the_scopes_it_declares() {
    let deployment = Deployment::new();
    deployment.seed_npm(&[("npm-acme", json!({ "scopes": ["@acme"] }))]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();
    let bytes = b"bytes".to_vec();
    let put = |name: &str, path: &str| {
        call(
            dir,
            port,
            "PUT",
            path,
            &token,
            Some(&publication(name, "1.0.0", &bytes)),
        )
        .status
    };
    assert_eq!(put("@acme/widget", "/npm/npm-acme/@acme%2fwidget"), 201);
    assert_eq!(put("@other/widget", "/npm/npm-acme/@other%2fwidget"), 403);
    assert_eq!(put("widget", "/npm/npm-acme/widget"), 403);
    // The policy also applies to the dist-tags of someone else's package.
    let tags = "/npm/npm-acme/-/package/@other%2fwidget/dist-tags/beta";
    let tag = |method: &str| call(dir, port, method, tags, &token, Some(&json!("1.0.0"))).status;
    assert_eq!(tag("PUT"), 403);
    assert_eq!(tag("DELETE"), 403);
    assert_eq!(
        call(
            dir,
            port,
            "GET",
            "/npm/npm-acme/@other%2fwidget",
            &token,
            None
        )
        .status,
        404,
        "a package the scope policy refused was stored"
    );
    support::stop(&mut service);
}

#[test]
fn proxies_and_groups_do_not_accept_publications() {
    let deployment = Deployment::new();
    deployment.seed_npm(&[("npm-hosted", Value::Null)]);
    deployment.seed_npm_proxies(&[(
        "npm-central",
        json!({ "upstream": { "id": "central", "url": "http://127.0.0.1:9/", "scopes": ["/"] } }),
    )]);
    deployment.seed_npm_groups(&[("npm-all", &["npm-hosted", "npm-central"])]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service =
        deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", "127.0.0.1:9;private;http")]);
    let port = service.port;
    let dir = deployment.directory.path();
    let body = publication("widget", "1.0.0", b"bytes");
    for repository in ["npm-central", "npm-all"] {
        let refused = call(
            dir,
            port,
            "PUT",
            &format!("/npm/{repository}/widget"),
            &token,
            Some(&body),
        );
        assert_eq!(refused.status, 405, "{repository} accepted a publication");
        let tag = call(
            dir,
            port,
            "PUT",
            &format!("/npm/{repository}/-/package/widget/dist-tags/beta"),
            &token,
            Some(&json!("1.0.0")),
        );
        assert_eq!(tag.status, 405, "{repository} accepted a dist-tag change");
    }
    support::stop(&mut service);
}

#[test]
fn simultaneous_publications_of_one_package_are_all_kept() {
    let deployment = Deployment::new();
    deployment.seed_npm(&[("npm-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path();

    // Four versions at once: each reads the packument, adds its own and
    // writes with a precondition; the ones that lose the race re-read and retry.
    let statuses: Vec<u16> = std::thread::scope(|scope| {
        let handles: Vec<_> = (1..=4)
            .map(|n| {
                let token = &token;
                scope.spawn(move || {
                    call(
                        dir,
                        port,
                        "PUT",
                        "/npm/npm-hosted/widget",
                        token,
                        Some(&publication(
                            "widget",
                            &format!("1.0.{n}"),
                            format!("bytes {n}").as_bytes(),
                        )),
                    )
                    .status
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("a publisher"))
            .collect()
    });
    assert_eq!(statuses, vec![201; 4], "a concurrent publication was lost");

    let packument = call(dir, port, "GET", "/npm/npm-hosted/widget", &token, None);
    let document = json_of(&packument);
    for n in 1..=4 {
        assert!(
            document["versions"][format!("1.0.{n}")].is_object(),
            "the version 1.0.{n} is missing from the packument"
        );
    }
    support::stop(&mut service);
}

/// HSP-338: npm separates metadata limits from tarball payload limits and
/// enforces the global in-flight memory budget with native JSON errors.
#[test]
fn upload_budget_separates_metadata_from_payload_and_bounds_in_flight_memory() {
    let deployment = Deployment::new();
    deployment.seed_npm(&[("npm-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[
        ("HODEI_SERVER__MAX_BODY_SIZE", "65536"),
        ("HODEI_UPLOAD_BUDGET__MAX_METADATA_BYTES", "4096"),
        ("HODEI_UPLOAD_BUDGET__MAX_IN_FLIGHT_BYTES", "65536"),
        ("HODEI_UPLOAD_BUDGET__ACQUIRE_TIMEOUT_MS", "0"),
    ]);
    let port = service.port;
    let dir = deployment.directory.path();

    // 1. A 16 KiB tarball fits both payload (64 KiB) and global in-flight
    // memory (~37 KiB peak <= 64 KiB) -> 201 Created.
    let ok_tarball = vec![0x42u8; 16 * 1024];
    let created = call(
        dir,
        port,
        "PUT",
        "/npm/npm-hosted/okpkg",
        &token,
        Some(&publication("okpkg", "1.0.0", &ok_tarball)),
    );
    assert_eq!(
        created.status,
        201,
        "{}",
        String::from_utf8_lossy(&created.body)
    );

    // 2. Small tarball with 8 KiB metadata (> 4 KiB max_metadata_bytes) -> 413 JSON.
    let mut big_meta = publication("bigmeta", "1.0.0", b"tiny");
    big_meta["description"] = json!("m".repeat(8192));
    let refused_meta = call(
        dir,
        port,
        "PUT",
        "/npm/npm-hosted/bigmeta",
        &token,
        Some(&big_meta),
    );
    assert_eq!(
        refused_meta.status,
        413,
        "{}",
        String::from_utf8_lossy(&refused_meta.body)
    );
    assert!(json_of(&refused_meta)["error"].is_string());

    // 3. Oversized dist-tag body (> 4 KiB metadata limit) -> 413 JSON.
    let refused_tag = call(
        dir,
        port,
        "PUT",
        "/npm/npm-hosted/-/package/okpkg/dist-tags/beta",
        &token,
        Some(&json!("1".repeat(8192))),
    );
    assert_eq!(refused_tag.status, 413);
    assert!(json_of(&refused_tag)["error"].is_string());

    // 4. Single tarball whose peak RAM exceeds the 64 KiB global in-flight
    // budget (40 KiB tarball -> ~93 KiB peak > 64 KiB) -> 413 JSON.
    let over_global = vec![0x77u8; 40 * 1024];
    let refused_global = call(
        dir,
        port,
        "PUT",
        "/npm/npm-hosted/overbudget",
        &token,
        Some(&publication("overbudget", "1.0.0", &over_global)),
    );
    assert_eq!(
        refused_global.status,
        413,
        "{}",
        String::from_utf8_lossy(&refused_global.body)
    );
    assert!(json_of(&refused_global)["error"].is_string());

    // Neither rejected package was published.
    assert_eq!(
        call(dir, port, "GET", "/npm/npm-hosted/bigmeta", &token, None).status,
        404
    );
    assert_eq!(
        call(dir, port, "GET", "/npm/npm-hosted/overbudget", &token, None).status,
        404
    );

    support::stop(&mut service);
}

/// HSP-346 (AC1/AC2): a real failure between phase 1 (tarball published in
/// Dgraph) and phase 2 (packument snapshot commit) triggers clean compensation
/// so no orphan tarball remains exposed in Dgraph, and a subsequent publish
/// succeeds cleanly.
#[test]
fn phase2_failure_compensates_cleanly_in_dgraph_and_allows_subsequent_publish() {
    use hodei_catalog::{CatalogError, CatalogReader};

    let deployment = Deployment::new();
    deployment.seed_npm(&[("npm-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let dir = deployment.directory.path();
    let tarball = vec![0x5Au8; 4096];

    // Quota fits the 4096-byte tarball in phase 1 (leaving 104 bytes), so
    // phase 2 fails closed with 413 when persisting the ~600-byte packument.
    let quota_limit = (tarball.len() + 104).to_string();
    let mut service =
        deployment.start(&[("HODEI_QUOTA__MAX_STORED_BYTES_PER_ACCOUNT", &quota_limit)]);
    let port = service.port;

    let failed = call(
        dir,
        port,
        "PUT",
        "/npm/npm-hosted/compkg",
        &token,
        Some(&publication("compkg", "1.0.0", &tarball)),
    );
    assert_eq!(
        failed.status,
        413,
        "phase-2 quota refusal must fail closed: {}",
        String::from_utf8_lossy(&failed.body)
    );

    // Clean compensation removed the phase-1 tarball: neither tarball nor
    // packument is visible over HTTP.
    assert_eq!(
        call(
            dir,
            port,
            "GET",
            "/npm/npm-hosted/compkg/-/compkg-1.0.0.tgz",
            &token,
            None
        )
        .status,
        404,
        "clean compensation must remove the phase-1 orphan tarball"
    );
    assert_eq!(
        call(dir, port, "GET", "/npm/npm-hosted/compkg", &token, None).status,
        404
    );

    // Verify directly against real Dgraph that no orphan asset row survived.
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    rt.block_on(async {
        let tenant = deployment.graph.as_ref().expect("real Dgraph tenant");
        let store = tenant.catalog_store().await;
        let asset = store
            .asset(FIRST_ACCOUNT, "npm-hosted", "compkg/-/compkg-1.0.0.tgz")
            .await;
        assert!(
            matches!(asset, Err(CatalogError::Missing { .. })),
            "Dgraph must not retain an orphan tarball after phase-2 rollback: {asset:?}"
        );
    });

    support::stop(&mut service);

    // Restart over the same Dgraph namespace with normal quota: retry succeeds cleanly.
    let mut service = deployment.start(&[]);
    let port = service.port;
    let created = call(
        dir,
        port,
        "PUT",
        "/npm/npm-hosted/compkg",
        &token,
        Some(&publication("compkg", "1.0.0", &tarball)),
    );
    assert_eq!(
        created.status,
        201,
        "{}",
        String::from_utf8_lossy(&created.body)
    );
    let dl = call(
        dir,
        port,
        "GET",
        "/npm/npm-hosted/compkg/-/compkg-1.0.0.tgz",
        &token,
        None,
    );
    assert_eq!(dl.status, 200);
    assert_eq!(dl.body, tarball);
    support::stop(&mut service);
}

/// HSP-346 (AC1/AC2): when phase 1 already committed a tarball in real Dgraph
/// without a packument entry (simulating a crash or failed rollback), retrying
/// with a different digest fails closed (403) without overwriting, while
/// retrying with the exact same digest recovers idempotently (201).
#[test]
fn phase1_orphan_in_dgraph_recovers_idempotently_for_same_digest_and_rejects_different_digest() {
    use hodei_catalog::{CatalogReader, CatalogWriter, PackageCoordinates, Publication};
    use hodei_evidence::domain::content::ContentDigest;
    use hodei_hub::blob::{BlobStore, CommitExpectation, FileBlobStore};

    let deployment = Deployment::new();
    deployment.seed_npm(&[("npm-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let dir = deployment.directory.path();

    let tarball_a = b"npm-dgraph-orphan-original-tarball-bytes".to_vec();
    let tarball_b = b"npm-dgraph-orphan-TAMPERED-tarball-bytes".to_vec();
    let digest_a = ContentDigest::of_bytes(&tarball_a);

    // Seed an orphan phase-1 tarball directly into CAS + real Dgraph (without packument),
    // simulating a crash right between phase 1 and phase 2.
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    rt.block_on(async {
        let blob_store = FileBlobStore::new(&deployment.cas).expect("cas store");
        let mut session = blob_store.begin().await.expect("begin blob");
        session.append(&tarball_a).await.expect("append blob");
        session
            .commit(CommitExpectation {
                digest: digest_a.clone(),
                length: tarball_a.len() as u64,
            })
            .await
            .expect("commit blob");

        let tenant = deployment.graph.as_ref().expect("real Dgraph tenant");
        let catalog = tenant.catalog_store().await;
        catalog
            .publish(
                FIRST_ACCOUNT,
                Publication {
                    repository: "npm-hosted".to_string(),
                    asset_path: "recoverpkg/-/recoverpkg-1.0.0.tgz".to_string(),
                    coordinates: PackageCoordinates {
                        package_name: "recoverpkg".to_string(),
                        package_version: "1.0.0".to_string(),
                    },
                    digest: digest_a.clone(),
                    size_bytes: tarball_a.len() as u64,
                    tags: Vec::new(),
                    actor: "hrn:hodei:iam::acme:User/alice".to_string(),
                    correlation_id: "hsp346-seed-orphan".to_string(),
                    overwrite: false,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .expect("seed orphan phase-1 tarball in Dgraph");
    });

    let mut service = deployment.start(&[]);
    let port = service.port;

    // Packument does not exist yet.
    assert_eq!(
        call(dir, port, "GET", "/npm/npm-hosted/recoverpkg", &token, None).status,
        404
    );

    // 1. Retry with DIFFERENT digest must fail closed with 403 without overwriting.
    let rejected = call(
        dir,
        port,
        "PUT",
        "/npm/npm-hosted/recoverpkg",
        &token,
        Some(&publication("recoverpkg", "1.0.0", &tarball_b)),
    );
    assert_eq!(
        rejected.status,
        403,
        "different-digest retry must fail closed: {}",
        String::from_utf8_lossy(&rejected.body)
    );
    assert_eq!(
        call(dir, port, "GET", "/npm/npm-hosted/recoverpkg", &token, None).status,
        404
    );
    rt.block_on(async {
        let tenant = deployment.graph.as_ref().expect("real Dgraph tenant");
        let catalog = tenant.catalog_store().await;
        let stored = catalog
            .asset(
                FIRST_ACCOUNT,
                "npm-hosted",
                "recoverpkg/-/recoverpkg-1.0.0.tgz",
            )
            .await
            .expect("orphan tarball must remain untouched");
        assert_eq!(stored.digest, digest_a);
    });

    // 2. Retry with EXACT SAME digest recovers idempotently -> 201 Created.
    let recovered = call(
        dir,
        port,
        "PUT",
        "/npm/npm-hosted/recoverpkg",
        &token,
        Some(&publication("recoverpkg", "1.0.0", &tarball_a)),
    );
    assert_eq!(
        recovered.status,
        201,
        "same-digest retry must recover idempotently: {}",
        String::from_utf8_lossy(&recovered.body)
    );

    // Packument and tarball download both work with the original bytes & integrity.
    let packument = call(dir, port, "GET", "/npm/npm-hosted/recoverpkg", &token, None);
    assert_eq!(packument.status, 200);
    let doc = json_of(&packument);
    assert_eq!(
        doc["versions"]["1.0.0"]["dist"]["integrity"],
        json!(the_integrity(&tarball_a))
    );
    let dl = call(
        dir,
        port,
        "GET",
        "/npm/npm-hosted/recoverpkg/-/recoverpkg-1.0.0.tgz",
        &token,
        None,
    );
    assert_eq!(dl.status, 200);
    assert_eq!(dl.body, tarball_a);

    // 3. Once published in the packument, repeating the version still returns 403.
    let dup = call(
        dir,
        port,
        "PUT",
        "/npm/npm-hosted/recoverpkg",
        &token,
        Some(&publication("recoverpkg", "1.0.0", &tarball_a)),
    );
    assert_eq!(dup.status, 403);

    support::stop(&mut service);
}

/// Verifies `DgraphCatalogStore::publish_pair` directly against real Dgraph:
/// - Failed snapshot precondition creates neither artifact nor snapshot.
/// - Conflicting artifact digest fails closed without modifying the snapshot.
/// - Two concurrent `publish_pair` writers racing on the same artifact never
///   corrupt or delete the committed pair (exactly one commits; the loser gets
///   `PreconditionFailed`).
/// - A preexisting identical-digest orphan artifact is preserved while the
///   snapshot commits atomically.
#[test]
fn dgraph_publish_pair_enforces_atomicity_immutability_and_concurrent_consistency() {
    use hodei_catalog::{
        AssetDisposition, CatalogError, CatalogReader, CatalogWriter, PackageCoordinates,
        Precondition, Publication,
    };
    use hodei_evidence::domain::content::ContentDigest;

    let deployment = Deployment::new();
    deployment.seed_npm(&[("npm-hosted", Value::Null)]);

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    rt.block_on(async {
        let tenant = deployment.graph.as_ref().expect("real Dgraph tenant");
        let store = tenant.catalog_store().await;

        let art_a = ContentDigest::of_bytes(b"dgraph-pair-tarball-a");
        let art_b = ContentDigest::of_bytes(b"dgraph-pair-tarball-b-different");
        let snap_1 = ContentDigest::of_bytes(b"{\"v\":\"1.0.0\",\"writer\":\"a\"}");
        let snap_2 = ContentDigest::of_bytes(b"{\"v\":\"1.0.0\",\"writer\":\"b\"}");
        let stale_snap = ContentDigest::of_bytes(b"{\"stale\":true}");

        let make_art =
            |path: &str, pkg: &str, ver: &str, digest: &ContentDigest, size: u64, corr: &str| {
                Publication {
                    repository: "npm-hosted".to_string(),
                    asset_path: path.to_string(),
                    coordinates: PackageCoordinates {
                        package_name: pkg.to_string(),
                        package_version: ver.to_string(),
                    },
                    digest: digest.clone(),
                    size_bytes: size,
                    tags: Vec::new(),
                    actor: "hrn:hodei:iam::acme:User/alice".to_string(),
                    correlation_id: corr.to_string(),
                    overwrite: false,
                    precondition: None,
                    subject: None,
                }
            };
        let make_snap = |path: &str,
                         pkg: &str,
                         digest: &ContentDigest,
                         size: u64,
                         pre: Precondition,
                         corr: &str| {
            Publication {
                repository: "npm-hosted".to_string(),
                asset_path: path.to_string(),
                coordinates: PackageCoordinates {
                    package_name: format!("{pkg}#packument"),
                    package_version: digest.value.clone(),
                },
                digest: digest.clone(),
                size_bytes: size,
                tags: Vec::new(),
                actor: "hrn:hodei:iam::acme:User/alice".to_string(),
                correlation_id: corr.to_string(),
                overwrite: true,
                precondition: Some(pre),
                subject: None,
            }
        };

        // 1. Stale snapshot precondition rejects atomically: NEITHER artifact NOR snapshot is created.
        let pre_err = store
            .publish_pair(
                FIRST_ACCOUNT,
                make_art(
                    "atomic/-/atomic-1.0.0.tgz",
                    "atomic",
                    "1.0.0",
                    &art_a,
                    21,
                    "c-stale",
                ),
                make_snap(
                    "atomic",
                    "atomic",
                    &snap_1,
                    26,
                    Precondition::Present(vec![stale_snap]),
                    "c-stale",
                ),
            )
            .await
            .expect_err("stale precondition must fail");
        assert!(matches!(pre_err, CatalogError::PreconditionFailed { .. }));
        assert!(matches!(
            store
                .asset(FIRST_ACCOUNT, "npm-hosted", "atomic/-/atomic-1.0.0.tgz")
                .await,
            Err(CatalogError::Missing { .. })
        ));
        assert!(matches!(
            store.asset(FIRST_ACCOUNT, "npm-hosted", "atomic").await,
            Err(CatalogError::Missing { .. })
        ));

        // 2. Concurrent `publish_pair` race for the exact same artifact (`Precondition::Absent`).
        let (res_a, res_b) = tokio::join!(
            store.publish_pair(
                FIRST_ACCOUNT,
                make_art(
                    "atomic/-/atomic-1.0.0.tgz",
                    "atomic",
                    "1.0.0",
                    &art_a,
                    21,
                    "c-race-a"
                ),
                make_snap(
                    "atomic",
                    "atomic",
                    &snap_1,
                    26,
                    Precondition::Absent,
                    "c-race-a"
                ),
            ),
            store.publish_pair(
                FIRST_ACCOUNT,
                make_art(
                    "atomic/-/atomic-1.0.0.tgz",
                    "atomic",
                    "1.0.0",
                    &art_a,
                    21,
                    "c-race-b"
                ),
                make_snap(
                    "atomic",
                    "atomic",
                    &snap_2,
                    26,
                    Precondition::Absent,
                    "c-race-b"
                ),
            ),
        );
        let (winner, loser) = match (res_a, res_b) {
            (Ok(w), Err(l)) | (Err(l), Ok(w)) => (w, l),
            other => panic!(
                "expected exactly one winner and one PreconditionFailed loser, got {other:?}"
            ),
        };
        assert!(winner.artifact.created);
        assert_eq!(winner.artifact.disposition, AssetDisposition::Created);
        assert!(winner.snapshot.created);
        assert!(
            matches!(loser, CatalogError::PreconditionFailed { .. }),
            "expected PreconditionFailed for loser, got {loser:?}"
        );
        let winning_snap_digest = winner.snapshot.asset.digest.clone();

        // Both artifact and snapshot are present and consistent in Dgraph.
        let stored_art = store
            .asset(FIRST_ACCOUNT, "npm-hosted", "atomic/-/atomic-1.0.0.tgz")
            .await
            .expect("winning artifact must exist");
        assert_eq!(stored_art.digest, art_a);
        let stored_snap = store
            .asset(FIRST_ACCOUNT, "npm-hosted", "atomic")
            .await
            .expect("winning snapshot must exist");
        assert_eq!(stored_snap.digest, winning_snap_digest);

        // 3. Conflicting artifact digest fails closed without touching the existing snapshot.
        let snap_3 = ContentDigest::of_bytes(b"{\"v\":\"1.0.0\",\"tampered\":true}");
        let conflict = store
            .publish_pair(
                FIRST_ACCOUNT,
                make_art(
                    "atomic/-/atomic-1.0.0.tgz",
                    "atomic",
                    "1.0.0",
                    &art_b,
                    31,
                    "c-conflict",
                ),
                make_snap(
                    "atomic",
                    "atomic",
                    &snap_3,
                    30,
                    Precondition::Present(vec![winning_snap_digest.clone()]),
                    "c-conflict",
                ),
            )
            .await
            .expect_err("conflicting artifact digest must fail closed");
        assert!(matches!(conflict, CatalogError::Conflict { .. }));
        assert_eq!(
            store
                .asset(FIRST_ACCOUNT, "npm-hosted", "atomic")
                .await
                .unwrap()
                .digest,
            winning_snap_digest
        );

        // 4. Preexisting identical-digest orphan artifact is preserved while snapshot commits.
        store
            .publish(
                FIRST_ACCOUNT,
                make_art(
                    "orphan/-/orphan-1.0.0.tgz",
                    "orphan",
                    "1.0.0",
                    &art_a,
                    21,
                    "c-seed",
                ),
            )
            .await
            .expect("seed orphan artifact");
        let recovered = store
            .publish_pair(
                FIRST_ACCOUNT,
                make_art(
                    "orphan/-/orphan-1.0.0.tgz",
                    "orphan",
                    "1.0.0",
                    &art_a,
                    21,
                    "c-rec",
                ),
                make_snap(
                    "orphan",
                    "orphan",
                    &snap_1,
                    26,
                    Precondition::Absent,
                    "c-rec",
                ),
            )
            .await
            .expect("identical-digest orphan must recover atomically");
        assert!(!recovered.artifact.created);
        assert_eq!(recovered.artifact.disposition, AssetDisposition::Unchanged);
        assert!(recovered.snapshot.created);
        assert_eq!(recovered.snapshot.disposition, AssetDisposition::Created);
    });
}

/// Concurrent HTTP publishes for the exact same npm version (both identical
/// digest and competing different digests) against real Dgraph keep packument
/// and tarball strictly consistent: exactly one wins (201), losers fail closed
/// (403), and the announced tarball is never deleted or corrupted.
#[test]
fn concurrent_same_version_publish_preserves_announced_tarball_and_packument_in_dgraph() {
    use std::sync::{Arc, Barrier};

    let deployment = Deployment::new();
    deployment.seed_npm(&[("npm-hosted", Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[]);
    let port = service.port;
    let dir = deployment.directory.path().to_path_buf();

    // 1. Four concurrent writers publishing the exact same version and tarball.
    let tarball = b"npm-concurrent-same-version-tarball-payload".to_vec();
    let payload = publication("samever", "1.0.0", &tarball);
    let barrier = Arc::new(Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let dir = dir.clone();
            let token = token.clone();
            let payload = payload.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                call(
                    &dir,
                    port,
                    "PUT",
                    "/npm/npm-hosted/samever",
                    &token,
                    Some(&payload),
                )
            })
        })
        .collect();
    let statuses: Vec<u16> = handles
        .into_iter()
        .map(|h| h.join().expect("publisher thread").status)
        .collect();
    let created_count = statuses.iter().filter(|&&s| s == 201).count();
    let forbidden_count = statuses.iter().filter(|&&s| s == 403).count();
    assert_eq!(
        created_count, 1,
        "exactly one concurrent npm publish must return 201: {statuses:?}"
    );
    assert_eq!(
        forbidden_count, 3,
        "all losing concurrent npm publishes must fail closed with 403: {statuses:?}"
    );

    // Packument and tarball both exist and match byte-for-byte.
    let packument = call(&dir, port, "GET", "/npm/npm-hosted/samever", &token, None);
    assert_eq!(packument.status, 200);
    assert_eq!(
        json_of(&packument)["versions"]["1.0.0"]["dist"]["integrity"],
        json!(the_integrity(&tarball))
    );
    let dl = call(
        &dir,
        port,
        "GET",
        "/npm/npm-hosted/samever/-/samever-1.0.0.tgz",
        &token,
        None,
    );
    assert_eq!(dl.status, 200);
    assert_eq!(dl.body, tarball);

    // 2. Two concurrent writers publishing the same version with DIFFERENT tarballs.
    let tarball_a = b"npm-concurrent-conflict-tarball-ALPHA".to_vec();
    let tarball_b = b"npm-concurrent-conflict-tarball-BRAVO-DIFFERENT".to_vec();
    let payload_a = publication("conflictver", "1.0.0", &tarball_a);
    let payload_b = publication("conflictver", "1.0.0", &tarball_b);
    let barrier2 = Arc::new(Barrier::new(2));
    let h1 = {
        let dir = dir.clone();
        let token = token.clone();
        let barrier = Arc::clone(&barrier2);
        std::thread::spawn(move || {
            barrier.wait();
            call(
                &dir,
                port,
                "PUT",
                "/npm/npm-hosted/conflictver",
                &token,
                Some(&payload_a),
            )
            .status
        })
    };
    let h2 = {
        let dir = dir.clone();
        let token = token.clone();
        let barrier = Arc::clone(&barrier2);
        std::thread::spawn(move || {
            barrier.wait();
            call(
                &dir,
                port,
                "PUT",
                "/npm/npm-hosted/conflictver",
                &token,
                Some(&payload_b),
            )
            .status
        })
    };
    let mut pair_statuses = vec![h1.join().unwrap(), h2.join().unwrap()];
    pair_statuses.sort_unstable();
    assert_eq!(pair_statuses, vec![201, 403]);

    // Downloaded tarball MUST match the exact integrity announced in the packument.
    let packument = call(
        &dir,
        port,
        "GET",
        "/npm/npm-hosted/conflictver",
        &token,
        None,
    );
    assert_eq!(packument.status, 200);
    let announced_integrity = json_of(&packument)["versions"]["1.0.0"]["dist"]["integrity"]
        .as_str()
        .expect("announced integrity")
        .to_string();
    let dl = call(
        &dir,
        port,
        "GET",
        "/npm/npm-hosted/conflictver/-/conflictver-1.0.0.tgz",
        &token,
        None,
    );
    assert_eq!(dl.status, 200);
    assert_eq!(
        the_integrity(&dl.body),
        announced_integrity,
        "tarball bytes must strictly match the integrity announced in the packument"
    );

    support::stop(&mut service);
}
