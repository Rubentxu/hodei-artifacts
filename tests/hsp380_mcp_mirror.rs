//! HSP-380: the mirror of the official MCP registry.
//!
//! What is measured here is the **mirror**: that it synchronizes the
//! descriptors of the **configured** upstream in a paginated, idempotent
//! and resumable way, that it keeps the **provenance** and demands a
//! **revision**, and that it is neither a proxy of an MCP session nor an
//! automatic download of remotes.
//!
//! The upstream of the laboratory is **a real upstream**: it listens on a
//! loopback port and speaks HTTP with the reading dialect of the
//! contract. That is why what is measured here is the whole path: the
//! egress allow-list, the scope of the paths, the opaque cursor, the
//! watermark and the state of the package.
//!
//! The oracle is the one of the statement: a compatible registry with
//! **two versions**, with pagination and with a retirement; the consumer
//! of the API and the download of the package; and the negative test of
//! a URL outside the allow-list.

use std::sync::Arc;

use axum::http::StatusCode;
use hodei_catalog::{CatalogWriter, PackageCoordinates, Publication, RepositoryFormat};
use hodei_hub::blob::{BlobStore, FileBlobStore};
use serde_json::{Value, json};
use tower::ServiceExt;

mod support;

use support::mcp_mirror_lab::{
    ACCOUNT, MemoryCatalog, PUBLIC_BASE_URL, UpstreamRecord, cedar, request, the_app, the_app_with,
    the_app_with_audit_sink, the_app_with_plane, the_plane, the_plane_of_a_forbidden_upstream,
    the_plane_with, the_plane_with_page_limit, the_scripted_upstream, the_upstream,
};

// ---------------------------------------------------------------------------
// The fixture of the upstream
// ---------------------------------------------------------------------------

/// The name of the server of the fixture.
const SERVER: &str = "io.modelcontextprotocol/filesystem";

/// The name of the retired server of the fixture.
const RETIRED: &str = "io.modelcontextprotocol/retired";

/// The name of the server whose package lives elsewhere.
const EXTERNAL: &str = "io.modelcontextprotocol/external";

/// The tarball of the package that this deployment hosts.
fn the_tarball() -> Vec<u8> {
    b"a tarball that is a package of the test".to_vec()
}

/// The digest of the tarball, in hexadecimal.
fn the_tarball_digest() -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(the_tarball());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The records of the upstream of the laboratory.
///
/// **Two versions** of a server, one **retirement** and an **external**
/// package.
///
/// The two versions are `1.99.0` and `2.0.0`: the listing of the upstream
/// orders them **as text** (`1.99.0` before `2.0.0`) and its mark of the
/// latest version is on `2.0.0`, which is the greatest by precedence.
/// That is the trap of the upstream, reproduced: the first result of a
/// server is **not** its latest version, and the mirror does not recompute
/// it.
fn the_records() -> Vec<UpstreamRecord> {
    vec![
        UpstreamRecord::of(SERVER, "1.99.0", false),
        UpstreamRecord::of(SERVER, "2.0.0", true).with_packages(json!([{
            "registryType": "npm",
            "registryBaseUrl": format!("{PUBLIC_BASE_URL}/npm/npm-packages"),
            "identifier": "weather-mcp",
            "version": "1.0.0",
            "fileSha256": the_tarball_digest(),
            "transport": { "type": "stdio" }
        }])),
        UpstreamRecord::of(RETIRED, "0.1.0", false).with_status("deleted"),
        UpstreamRecord::of(EXTERNAL, "1.0.0", false).with_packages(json!([{
            "registryType": "npm",
            "registryBaseUrl": "https://registry.npmjs.org",
            "identifier": "weather-mcp",
            "version": "1.0.0",
            "fileSha256": the_tarball_digest(),
            "transport": { "type": "stdio" }
        }])),
    ]
}

/// The catalog of the laboratory, with the repository of the mirror and the
/// package that the descriptor points at.
async fn the_catalog(catalog: &Arc<MemoryCatalog>, dir: &tempfile::TempDir) {
    catalog.add_repository(ACCOUNT, "mcp-mirror", RepositoryFormat::Raw);
    catalog.add_repository(ACCOUNT, "npm-packages", RepositoryFormat::Npm);
    let store = FileBlobStore::new(dir.path().join("cas")).expect("the store");
    store
        .put(&the_tarball())
        .await
        .expect("the tarball is stored");
    catalog
        .publish(
            ACCOUNT,
            Publication {
                repository: "npm-packages".to_string(),
                asset_path: "weather-mcp/-/weather-mcp-1.0.0.tgz".to_string(),
                coordinates: PackageCoordinates {
                    package_name: "weather-mcp".to_string(),
                    package_version: "1.0.0".to_string(),
                },
                digest: hodei_evidence::domain::content::ContentDigest::sha256(
                    the_tarball_digest(),
                ),
                size_bytes: the_tarball().len() as u64,
                tags: Vec::new(),
                actor: "alice".to_string(),
                correlation_id: "test".to_string(),
                overwrite: false,
                precondition: None,
                subject: None,
            },
        )
        .await
        .expect("the package is published");
}

/// The body of an answer, read as JSON.
async fn the_body(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("the body");
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// Runs the synchronization.
async fn the_sync(app: axum::Router, body: &str) -> Value {
    let response = app
        .oneshot(request(
            "POST",
            "/api/v1/mcp/mirror/sync",
            Some("alice"),
            Some(body),
        ))
        .await
        .expect("the response");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the synchronization answers what it did"
    );
    the_body(response).await
}

/// The listing of the mirror.
async fn the_listing(app: axum::Router, token: &str) -> Value {
    let response = app
        .oneshot(request(
            "GET",
            "/api/v1/mcp/mirror/servers",
            Some(token),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    the_body(response).await
}

/// Approves a mirrored descriptor.
async fn the_review(app: axum::Router, name: &str, version: &str, decision: &str) -> Value {
    let response = app
        .clone()
        .oneshot(request(
            "PUT",
            &format!(
                "/api/v1/mcp/mirror/descriptors/{}/versions/{version}",
                name.replace('/', "%2F")
            ),
            Some("alice"),
            Some(&format!(r#"{{"decision":"{decision}"}}"#)),
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK, "the revision answers");
    the_body(response).await
}

// ---------------------------------------------------------------------------
// The synchronization
// ---------------------------------------------------------------------------

/// The synchronization brings the descriptors of the upstream, and it
/// brings them **as the manufacturer published them**.
#[tokio::test]
async fn the_sync_brings_the_descriptors_of_the_upstream_verbatim() {
    let upstream = the_upstream(the_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app(&upstream, catalog.clone(), &dir);

    let answer = the_sync(app, "{}").await;
    let report = &answer["report"];
    assert_eq!(report["pages"], 1, "one page was read");
    assert_eq!(report["records"], 4, "the upstream sent four records");
    assert_eq!(report["created"], 4, "the four copies were written");
    assert_eq!(report["retired"], 1, "the upstream declared one retirement");
    assert_eq!(report["unchanged"], 0, "nothing was there before");
    assert_eq!(report["completed"], true, "the run reached the end");
    assert_eq!(
        answer["pending"].as_array().expect("the worklist").len(),
        4,
        "the four descriptors wait for a revision"
    );

    // The document of the manufacturer is stored **as it is**: the
    // description is the one the manufacturer wrote, not one that this
    // deployment composed.
    let assets = catalog.the_assets(ACCOUNT, "mcp-mirror");
    let documents: Vec<&hodei_catalog::AssetRecord> = assets
        .iter()
        .filter(|asset| asset.asset_path.starts_with("descriptors/"))
        .collect();
    assert_eq!(documents.len(), 4, "the four documents are there");
    let paths: Vec<&str> = documents
        .iter()
        .map(|asset| asset.asset_path.as_str())
        .collect();
    assert!(
        paths.contains(&"descriptors/io.modelcontextprotocol/filesystem/2.0.0.json"),
        "the document of the second version is there: {paths:?}"
    );
    let store = FileBlobStore::new(dir.path().join("cas")).expect("the store");
    let document = documents
        .iter()
        .find(|asset| asset.asset_path.ends_with("filesystem/2.0.0.json"))
        .expect("the document of the second version");
    let bytes = store
        .get(&document.digest)
        .await
        .expect("the document is stored");
    let stored: Value = serde_json::from_slice(&bytes).expect("the document is a document");
    assert_eq!(stored["name"], SERVER);
    assert_eq!(stored["version"], "2.0.0");
    assert_eq!(
        stored["description"],
        format!("the server {SERVER} of the manufacturer"),
        "the document is the one of the manufacturer"
    );
    assert_eq!(
        stored["$schema"],
        "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
        "the schema of the manufacturer is preserved"
    );
}

/// The synchronization is **idempotent**: the same page, read twice, leaves
/// the same state behind.
#[tokio::test]
async fn the_sync_is_idempotent() {
    let upstream = the_upstream(the_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app(&upstream, catalog.clone(), &dir);

    the_sync(app.clone(), "{}").await;
    let before: Vec<(String, String)> = catalog
        .the_assets(ACCOUNT, "mcp-mirror")
        .into_iter()
        .filter(|asset| asset.asset_path.starts_with("descriptors/"))
        .map(|asset| (asset.asset_path.clone(), asset.digest.value.clone()))
        .collect();

    let answer = the_sync(app, "{}").await;
    let report = &answer["report"];
    assert_eq!(report["created"], 0, "the second run wrote nothing");
    assert_eq!(report["unchanged"], 4, "the four copies were already there");
    assert_eq!(report["conflicts"], 0, "and there was no conflict");
    assert_eq!(report["retired"], 1, "the retirement is seen again");

    let after: Vec<(String, String)> = catalog
        .the_assets(ACCOUNT, "mcp-mirror")
        .into_iter()
        .filter(|asset| asset.asset_path.starts_with("descriptors/"))
        .map(|asset| (asset.asset_path.clone(), asset.digest.value.clone()))
        .collect();
    assert_eq!(before, after, "the documents did not move");
}

/// The synchronization is **resumable**: a run that stops at its limit
/// keeps the cursor and the watermark, and the next run continues.
#[tokio::test]
async fn the_sync_is_resumable() {
    let upstream = the_upstream(the_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app(&upstream, catalog.clone(), &dir);

    // The first run reads one page of two records and stops there.
    let first = the_sync(app.clone(), r#"{"limit":2,"max_pages":1}"#).await;
    assert_eq!(first["report"]["pages"], 1);
    assert_eq!(
        first["report"]["completed"], false,
        "the run did not finish"
    );
    assert_eq!(first["report"]["records"], 2, "the first page brought two");
    let cursor = first["report"]["next_cursor"]
        .as_str()
        .expect("the cursor of the upstream")
        .to_string();
    assert!(!cursor.is_empty(), "the cursor is not empty");

    // The second run continues from that cursor: it asks the upstream the
    // same thing and reads what was left.
    let second = the_sync(app, r#"{"limit":2,"max_pages":1}"#).await;
    assert_eq!(
        second["report"]["resumed_from"], cursor,
        "the run resumed the cursor of the upstream"
    );
    assert_eq!(second["report"]["completed"], true, "the run finished");
    assert_eq!(
        second["report"]["watermark"], "2026-11-01T00:00:00Z",
        "the mark of water is the greatest moment the upstream declared"
    );

    let assets = catalog.the_assets(ACCOUNT, "mcp-mirror");
    let documents = assets
        .iter()
        .filter(|asset| asset.asset_path.starts_with("descriptors/"))
        .count();
    assert_eq!(documents, 4, "the four descriptors are there");
}

/// The upstream that is not in the allow-list of the deployment is **not
/// visited**, and the synchronization says so with a `502`.
#[tokio::test]
async fn the_sync_of_an_upstream_outside_the_allowlist_is_refused() {
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app_with_plane(the_plane_of_a_forbidden_upstream(), catalog, &dir);

    let response = app
        .oneshot(request(
            "POST",
            "/api/v1/mcp/mirror/sync",
            Some("alice"),
            Some("{}"),
        ))
        .await
        .expect("the response");
    assert_eq!(
        response.status(),
        StatusCode::BAD_GATEWAY,
        "the upstream that is not allowed is not visited"
    );
    let body = the_body(response).await;
    assert_eq!(body["status"], 502);
}

// ---------------------------------------------------------------------------
// The listing and the revision
// ---------------------------------------------------------------------------

/// The listing applies the **approval**, the **retirement** and the
/// **isolation**.
#[tokio::test]
async fn the_listing_applies_the_approval_and_the_retirement() {
    let upstream = the_upstream(the_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app(&upstream, catalog.clone(), &dir);

    the_sync(app.clone(), "{}").await;

    // Nothing is approved yet, so the private listing is empty: the
    // synchronization publishes nothing that a client can see.
    let listing = the_listing(app.clone(), "alice").await;
    assert_eq!(
        listing["servers"].as_array().expect("the listing").len(),
        0,
        "a synchronized descriptor is not served until it is approved"
    );

    // The revision approves one of them.
    let review = the_review(app.clone(), SERVER, "2.0.0", "approve").await;
    assert_eq!(review["record"]["approval"]["state"], "approved");
    assert_eq!(
        review["record"]["approval"]["by"], "hrn:hodei:iam::acme:User/alice",
        "the revision says who decided"
    );

    let listing = the_listing(app.clone(), "alice").await;
    let servers = listing["servers"].as_array().expect("the listing");
    assert_eq!(servers.len(), 1, "only the approved one is served");
    assert_eq!(servers[0]["name"], SERVER);
    assert_eq!(servers[0]["version"], "2.0.0");

    // The retirement of the upstream hides its descriptor, even when it is
    // approved: the upstream says `deleted` and the mirror retires it.
    the_review(app.clone(), RETIRED, "0.1.0", "approve").await;
    let listing = the_listing(app.clone(), "alice").await;
    let servers = listing["servers"].as_array().expect("the listing");
    assert_eq!(servers.len(), 1, "the retired one is not served");
    assert!(
        !servers.iter().any(|server| server["name"] == RETIRED),
        "the retired descriptor is not in the listing"
    );

    // The revocation takes it out again.
    the_review(app.clone(), SERVER, "2.0.0", "revoke").await;
    let listing = the_listing(app.clone(), "alice").await;
    assert_eq!(
        listing["servers"].as_array().expect("the listing").len(),
        0,
        "a revoked approval is not served"
    );
}

/// The mirror of an account is **not** visible in the namespace of another
/// one.
#[tokio::test]
async fn the_mirror_of_an_account_is_isolated() {
    let upstream = the_upstream(the_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app(&upstream, catalog.clone(), &dir);

    the_sync(app.clone(), "{}").await;
    the_review(app.clone(), SERVER, "2.0.0", "approve").await;

    // Another account sees nothing.
    let listing = the_listing(app.clone(), "carol").await;
    assert_eq!(
        listing["servers"].as_array().expect("the listing").len(),
        0,
        "the mirror of an account is not visible in another one"
    );
    let response = app
        .oneshot(request(
            "GET",
            &format!(
                "/api/v1/mcp/mirror/servers/{}/versions/2.0.0",
                SERVER.replace('/', "%2F")
            ),
            Some("carol"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "the descriptor of another account is not found"
    );
}

/// The mark of the latest version is the **upstream's**, and the order of
/// the listing is **textual**: the two are two things.
#[tokio::test]
async fn the_mark_of_the_upstream_is_kept_and_the_textual_order_is_not_the_rule() {
    let upstream = the_upstream(the_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app(&upstream, catalog.clone(), &dir);

    the_sync(app.clone(), "{}").await;
    the_review(app.clone(), SERVER, "1.99.0", "approve").await;
    the_review(app.clone(), SERVER, "2.0.0", "approve").await;

    let listing = the_listing(app.clone(), "alice").await;
    let servers = listing["servers"].as_array().expect("the listing");
    let versions: Vec<&str> = servers
        .iter()
        .map(|server| server["version"].as_str().expect("the version"))
        .collect();
    assert_eq!(
        versions,
        vec!["1.99.0", "2.0.0"],
        "the listing goes by version **as text**, as the upstream does"
    );
    let marked: Vec<&str> = servers
        .iter()
        .filter(|server| server["provenance"]["is_latest"] == json!(true))
        .map(|server| server["version"].as_str().expect("the version"))
        .collect();
    assert_eq!(
        marked,
        vec!["2.0.0"],
        "the mark of the upstream is kept, and it is not the first of the listing"
    );
}

/// A copy that has expired is not served: the TTL rules.
#[tokio::test]
async fn a_stale_copy_is_not_served() {
    let upstream = the_upstream(the_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app_with_plane(
        the_plane_with(&upstream, std::time::Duration::from_secs(1)),
        catalog,
        &dir,
    );

    the_sync(app.clone(), "{}").await;
    the_review(app.clone(), SERVER, "2.0.0", "approve").await;
    let listing = the_listing(app.clone(), "alice").await;
    assert_eq!(
        listing["servers"].as_array().expect("the listing").len(),
        1,
        "the copy is fresh"
    );

    tokio::time::sleep(std::time::Duration::from_millis(1_200)).await;
    let listing = the_listing(app.clone(), "alice").await;
    assert_eq!(
        listing["servers"].as_array().expect("the listing").len(),
        0,
        "a copy that has expired is not served"
    );
}

// ---------------------------------------------------------------------------
// The consumer and the packages
// ---------------------------------------------------------------------------

/// A consumer discovers the descriptor of the upstream **through Hodei** and
/// obtains the package it points at.
#[tokio::test]
async fn a_consumer_discovers_the_descriptor_and_downloads_the_package() {
    let upstream = the_upstream(the_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app(&upstream, catalog.clone(), &dir);

    the_sync(app.clone(), "{}").await;
    the_review(app.clone(), SERVER, "2.0.0", "approve").await;

    // The consumer lists the mirror and finds the descriptor.
    let listing = the_listing(app.clone(), "alice").await;
    let servers = listing["servers"].as_array().expect("the listing");
    let descriptor = &servers[0];
    assert_eq!(descriptor["name"], SERVER);
    let package = &descriptor["packages"][0];
    assert_eq!(package["identifier"], "weather-mcp");
    assert_eq!(
        package["state"]["kind"], "hosted",
        "the package is hosted by this deployment"
    );
    assert_eq!(package["state"]["repository"], "npm-packages");
    assert_eq!(package["state"]["digest"], the_tarball_digest());

    // The detail carries the document **of the manufacturer**.
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            &format!(
                "/api/v1/mcp/mirror/servers/{}/versions/2.0.0",
                SERVER.replace('/', "%2F")
            ),
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    assert_eq!(body["server"]["name"], SERVER);
    assert_eq!(body["server"]["version"], "2.0.0");
    assert_eq!(
        body["record"]["provenance"]["upstream_id"], "official",
        "the provenance says where it came from"
    );

    // And the package is obtained from this deployment, with the digest
    // that the descriptor declares.
    let tarball = app
        .clone()
        .oneshot(request(
            "GET",
            "/npm/npm-packages/weather-mcp/-/weather-mcp-1.0.0.tgz",
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(tarball.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(tarball.into_body(), 1024 * 1024)
        .await
        .expect("the body");
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let found = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    assert_eq!(found, the_tarball_digest(), "the bytes are the package");
    assert_eq!(
        found,
        package["file_sha256"].as_str().expect("the digest"),
        "the digest is the one the descriptor declares"
    );
}

/// A package that lives **outside** of this deployment is not vendored, and
/// the address of the descriptor **does not** decide where the request goes.
#[tokio::test]
async fn an_external_package_is_not_vendored_and_is_never_fetched() {
    let upstream = the_upstream(the_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app(&upstream, catalog.clone(), &dir);

    the_sync(app.clone(), "{}").await;
    the_review(app.clone(), EXTERNAL, "1.0.0", "approve").await;

    let listing = the_listing(app.clone(), "alice").await;
    let servers = listing["servers"].as_array().expect("the listing");
    let descriptor = servers
        .iter()
        .find(|server| server["name"] == EXTERNAL)
        .expect("the descriptor of the external package");
    let package = &descriptor["packages"][0];
    assert_eq!(
        package["state"]["kind"], "not_vendored",
        "an external reference is not vendored: the mirror does not download packages"
    );
    assert_eq!(
        package["registry_base_url"], "https://registry.npmjs.org",
        "the reference is recorded as it is"
    );

    // The address of the descriptor is **not** a destination: the egress
    // client of the deployment refuses it.
    let plane = the_plane(&upstream);
    let outside = url::Url::parse("https://registry.npmjs.org/weather-mcp").expect("the url");
    assert!(
        plane.fetcher.check_destination(&outside).is_err(),
        "the address of the descriptor does not decide where the request goes"
    );
    let inside = url::Url::parse(&format!("{}/v0.1/servers", upstream.base)).expect("the url");
    assert!(
        plane.fetcher.check_destination(&inside).is_ok(),
        "the configured upstream is in the allow-list"
    );
}

/// The mirror is **not** a proxy of an MCP session: it proxies nothing, it
/// executes nothing and it downloads nothing on its own.
#[tokio::test]
async fn the_mirror_does_not_proxy_a_session_and_does_not_download() {
    let upstream = the_upstream(the_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app(&upstream, catalog.clone(), &dir);

    the_sync(app.clone(), "{}").await;
    the_review(app.clone(), SERVER, "2.0.0", "approve").await;
    let listing = the_listing(app.clone(), "alice").await;

    // The upstream was asked **once**, and only for the listing: no
    // remote was downloaded and no session was proxied.
    let asked = upstream.asked.lock().expect("the asked").clone();
    assert_eq!(asked.len(), 1, "the upstream was asked once");
    assert!(
        asked[0].is_empty(),
        "and it was asked for the listing, without a cursor"
    );

    // The document of the descriptor carries no instruction that this
    // deployment could have executed: it is the manufacturer's document.
    let servers = listing["servers"].as_array().expect("the listing");
    assert!(
        !servers[0].to_string().contains("command"),
        "the mirror does not carry instructions to run"
    );
}

/// The deployment **says** that it mirrors: the capability `mcp_mirror` of
/// `GET /api/v1/capabilities` says it, and a deployment without a declared
/// upstream says that it does not mirror.
///
/// The capability is declared in the matrix of the deployment, and it is what
/// a client reads to know whether the surface of the mirror exists before
/// asking for it.
#[tokio::test]
async fn the_deployment_says_that_it_mirrors() {
    let upstream = the_upstream(the_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;

    let app = the_app(&upstream, catalog.clone(), &dir);
    let response = app
        .clone()
        .oneshot(request("GET", "/api/v1/capabilities", Some("alice"), None))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    assert_eq!(
        body["deployment"]["mcp_mirror"]["available"], true,
        "a deployment with a declared upstream and with catalog and store mirrors"
    );

    // And one without a declared upstream does not mirror, and it says so
    // with the reason.
    let app = the_app_with(&upstream, catalog, &dir, cedar(), false);
    let response = app
        .oneshot(request("GET", "/api/v1/capabilities", Some("alice"), None))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    assert_eq!(body["deployment"]["mcp_mirror"]["available"], false);
    assert_eq!(
        body["deployment"]["mcp_mirror"]["reason"],
        "the MCP registry mirror is not configured in this deployment"
    );
}

/// The surface of the mirror is **not** the dialect of the contract: it is a
/// surface of Hodei, and it says where every descriptor came from.
#[tokio::test]
async fn the_listing_says_where_every_descriptor_came_from() {
    let upstream = the_upstream(the_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app(&upstream, catalog.clone(), &dir);

    the_sync(app.clone(), "{}").await;
    the_review(app.clone(), SERVER, "2.0.0", "approve").await;
    let listing = the_listing(app.clone(), "alice").await;
    let provenance = &listing["servers"][0]["provenance"];
    assert_eq!(provenance["upstream_id"], "official");
    assert_eq!(provenance["status"], "active");
    assert_eq!(
        provenance["published_at"], "2026-11-01T00:00:00+00:00",
        "the moment the upstream declared"
    );
    assert_eq!(
        provenance["document_digest"],
        hodei_evidence::domain::content::ContentDigest::of_bytes(
            &hodei_catalog::mcp::canonical_bytes(&json!({
                "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
                "name": SERVER,
                "description": format!("the server {SERVER} of the manufacturer"),
                "version": "2.0.0",
                "packages": [{
                    "registryType": "npm",
                    "registryBaseUrl": format!("{PUBLIC_BASE_URL}/npm/npm-packages"),
                    "identifier": "weather-mcp",
                    "version": "1.0.0",
                    "fileSha256": the_tarball_digest(),
                    "transport": { "type": "stdio" }
                }]
            }))
        )
        .value,
        "the digest is the one of the manufacturer's document"
    );
}

/// The client cannot **write** against the mirror: the reading surface does
/// not accept a write, and the synchronization surface does not accept a
/// write of the client against the upstream.
#[tokio::test]
async fn the_client_cannot_write_against_the_mirror() {
    let upstream = the_upstream(the_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app(&upstream, catalog.clone(), &dir);

    for (method, path) in [
        ("POST", "/api/v1/mcp/mirror/servers"),
        ("PUT", "/api/v1/mcp/mirror/servers"),
        ("DELETE", "/api/v1/mcp/mirror/servers"),
        (
            "POST",
            "/api/v1/mcp/mirror/descriptors/acme%2Fweather/versions/1.0.0",
        ),
    ] {
        let response = app
            .clone()
            .oneshot(request(method, path, Some("alice"), Some("{}")))
            .await
            .expect("the response");
        assert_eq!(
            response.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "{method} {path}: the mirror does not take that method"
        );
    }
}

/// The client cannot **touch** the repository of the mirror through the
/// **raw surface**, reading included: what lives there is what the
/// synchronization composed, and a byte the client writes there would be a
/// document that passes itself off as the manufacturer's — while a byte the
/// client **reads** there would be a record nobody approved, a retirement
/// the mirror hides, or a copy that has expired. The mirror serves only
/// through its own surface, which applies `is_servable`; the raw surface
/// knows nothing of that, so the whole repository is reserved, for reading
/// too.
///
/// The proof is with the principal that **can** write and read in any
/// repository, and with the repository **holding content**: a `403` that
/// depends on the principal missing a permission proves nothing, and a
/// reservation that only fires on an empty repository would leak the moment
/// the synchronization filled it. The records and the documents asked for
/// here are **pending**: nothing was approved in this deployment.
#[tokio::test]
async fn the_raw_surface_refuses_to_touch_the_mirror_of_the_account() {
    let upstream = the_upstream(the_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app(&upstream, catalog.clone(), &dir);

    // The synchronization fills the repository: the reservation has to hold
    // with content behind the door, not only on an empty one.
    the_sync(app.clone(), "{}").await;

    for (method, path) in [
        // The **reading** is reserved: a pending record and the verbatim
        // document behind it are not served through the side door.
        (
            "GET",
            "/repository/mcp-mirror/records/acme/weather/2.0.0.json",
        ),
        (
            "GET",
            "/repository/mcp-mirror/descriptors/acme/weather/2.0.0.json",
        ),
        (
            "HEAD",
            "/repository/mcp-mirror/records/acme/weather/2.0.0.json",
        ),
        (
            "PUT",
            "/repository/mcp-mirror/descriptors/acme/weather/1.0.0.json",
        ),
        (
            "DELETE",
            "/repository/mcp-mirror/records/acme/weather/1.0.0.json",
        ),
    ] {
        let response = app
            .clone()
            .oneshot(request(method, path, Some("alice"), Some("{}")))
            .await
            .expect("the response");
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "{method} {path}: the mirror of the account is reserved, reading included"
        );
    }

    // And the surface that **does** serve the mirror still serves what is
    // servable: the same record the raw surface refused is there, behind
    // the revision. It is pending, so the listing does not show it — the
    // mirror's own door decides, not the raw one.
    let listing = the_listing(app.clone(), "alice").await;
    assert_eq!(
        listing["servers"].as_array().expect("the listing").len(),
        0,
        "nothing is approved, so nothing is served, and the raw surface cannot bypass it"
    );
}

/// The **authenticator** that cannot answer is a `503`, and not a `401`:
/// the credential was fine.
#[tokio::test]
async fn an_authenticator_that_cannot_answer_is_a_service_unavailable() {
    let upstream = the_upstream(the_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = support::mcp_mirror_lab::the_app_with_an_unavailable_authenticator(
        &upstream, catalog, &dir,
    );
    let response = app
        .oneshot(request(
            "GET",
            "/api/v1/mcp/mirror/servers",
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "the verifier that cannot answer is not a credential that is not valid"
    );
}

/// The **authorization** that cannot be asked is a `503`, and the reading
/// that is not allowed is a `403`.
#[tokio::test]
async fn the_reading_of_the_mirror_is_authorized() {
    let upstream = the_upstream(the_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app(&upstream, catalog.clone(), &dir);
    the_sync(app.clone(), "{}").await;

    // Bob may read the registry of the descriptors, but not the mirror.
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/mcp/mirror/servers",
            Some("bob"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "the permission to read the mirror is denied"
    );
}

// ---------------------------------------------------------------------------
// The races of the mirror (HSP-386), arranged as facts
// ---------------------------------------------------------------------------

/// The race the auditor pointed at, arranged as a **fact** and not as a
/// race of luck: the synchronization reads the record of a descriptor,
/// and **while it stands at the door of its write** the revision revokes
/// the approval. The record the synchronization writes carries the
/// approval it read, so with an unconditional write the revocation comes
/// back to life: the descriptor is served again although the decision
/// that landed last said no.
///
/// The barrier is the hold of the catalog: the publication of the record
/// waits at the door **before** the catalog is touched, the revocation
/// lands in between, and the write continues after it. There is no sleep
/// and there is no probability: either the interleaving is exactly this
/// one, or the test does not end.
#[tokio::test]
async fn a_synchronization_that_reads_before_a_revocation_does_not_resurrect_it() {
    let upstream = the_upstream(vec![UpstreamRecord::of(SERVER, "2.0.0", true)]).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    // A copy that is born stale: every run rewrites the record, and the
    // rewrite is the write the race needs on the table.
    let plane = the_plane_with(&upstream, std::time::Duration::from_millis(1));
    let app = the_app_with_plane(plane, catalog.clone(), &dir);

    // The first synchronization writes the record, and the revision
    // approves it.
    the_sync(app.clone(), "{}").await;
    the_review(app.clone(), SERVER, "2.0.0", "approve").await;

    // The hold: the publication of the record waits at the door.
    let record_path = "records/io.modelcontextprotocol/filesystem/2.0.0.json";
    let (arrived, release) = catalog.hold_the_write_of(record_path);

    // The racing run: it reads the approved record, and it stops at the
    // door of its write.
    let runner = {
        let app = app.clone();
        tokio::spawn(async move { the_sync(app, "{}").await })
    };
    arrived.notified().await;

    // While the write stands at the door, the revision revokes the
    // approval, and its write goes through.
    the_review(app.clone(), SERVER, "2.0.0", "revoke").await;
    release.notify_one();
    runner.await.expect("the racing run answers");

    // The decision that landed last is the one that stands: the listing
    // does not serve the descriptor, and the reading denies it.
    let listing = the_listing(app.clone(), "alice").await;
    let servers = listing["servers"].as_array().expect("the listing");
    assert!(
        servers.is_empty(),
        "a revocation that landed under the synchronization stands: {servers:?}"
    );
    let detail = app
        .oneshot(request(
            "GET",
            "/api/v1/mcp/mirror/servers/io.modelcontextprotocol%2Ffilesystem/versions/2.0.0",
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(
        detail.status(),
        StatusCode::NOT_FOUND,
        "the reading denies the descriptor whose approval was revoked"
    );

    // And the record itself says the revocation, not the approval the
    // synchronization had already read.
    let store = FileBlobStore::new(dir.path().join("cas")).expect("the store");
    let assets = catalog.the_assets(ACCOUNT, "mcp-mirror");
    let asset = assets
        .iter()
        .find(|asset| asset.asset_path == record_path)
        .expect("the record is there");
    let bytes = store.get(&asset.digest).await.expect("the record bytes");
    let record: Value = serde_json::from_slice(&bytes).expect("the record is a record");
    assert_eq!(
        record["approval"]["state"],
        "revoked",
        "the record keeps the newest decision: {}",
        serde_json::to_string(&record).expect("the record")
    );
}

/// Two runs that overlap over the **state** of the synchronization: the
/// first one stops at its page limit and stands at the door of its
/// commit, and a whole second run commits in between. The commit of the
/// first one is then **stale**: with an unconditional write it would drag
/// the cursor back and move the watermark backwards, and the run that
/// follows would ask the upstream for less than what the run in between
/// already saw.
#[tokio::test]
async fn a_run_that_commits_after_another_does_not_move_the_watermark_backwards() {
    // Two records, one per page: the cut run of the race stops at its
    // limit, with a cursor on the table.
    let records = vec![
        UpstreamRecord::of(SERVER, "1.99.0", false),
        UpstreamRecord::of(SERVER, "2.0.0", true),
    ];
    let upstream = the_upstream(records).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app_with_plane(
        the_plane_with_page_limit(&upstream, 1),
        catalog.clone(),
        &dir,
    );

    // The hold: the commit of the state waits at the door.
    let (arrived, release) = catalog.hold_the_write_of("state.json");

    // The cut run: one page, a cursor on the table, and its commit
    // standing at the door — with the state it read at its beginning,
    // which is still nothing.
    let runner = {
        let app = app.clone();
        tokio::spawn(async move { the_sync(app, r#"{"max_pages":1}"#).await })
    };
    arrived.notified().await;

    // A whole second run commits in between: it reads the listing to the
    // end and leaves the cursor cleared and the watermark where the
    // upstream declared it.
    let second = the_sync(app.clone(), "{}").await;
    assert_eq!(
        second["report"]["completed"], true,
        "the run in between reaches the end"
    );
    assert!(
        !second["report"]["watermark"].is_null(),
        "the run in between leaves its watermark behind"
    );

    // The door opens: the stale commit continues. It must not drag the
    // cursor back, and it must not move the watermark backwards. And the
    // answer of the run that lost the race says what it **left behind**:
    // the cursor and the watermark of the state that stands, not the ones
    // it carried and did not land.
    release.notify_one();
    let loser = runner.await.expect("the cut run answers");
    assert_eq!(
        loser["report"]["watermark"], second["report"]["watermark"],
        "the answer of the loser reports the watermark that stands"
    );
    assert_eq!(
        loser["report"]["next_cursor"],
        Value::Null,
        "the answer of the loser reports the cursor that stands"
    );

    // The run that follows says what it asked the upstream with: the
    // watermark the run in between left, not the one the stale writer
    // saw. And the cursor of the run in between stands.
    let third = the_sync(app.clone(), "{}").await;
    assert_eq!(
        third["report"]["updated_since"], second["report"]["watermark"],
        "the watermark never moves backwards, not even under a stale writer"
    );
    assert_eq!(
        third["report"]["resumed_from"],
        Value::Null,
        "the cursor of the run that completed stands"
    );
}

// ---------------------------------------------------------------------------
// The residuals of the review (HSP-386, second round)
// ---------------------------------------------------------------------------

/// Two runs that overlap on the **same record** and see **different
/// listings**: the run that loses the race read the upstream **before**
/// the winner did. The record the loser writes carries the listing it
/// read, so with only the approval adopted on the retry the loser would
/// rewrite the record with its older listing — and a retirement the
/// winner saw and wrote would be **masked** behind an `active` again
/// (approved and active, the descriptor is served until the copy
/// expires). The retry adopts the record the winner left **whole**:
/// the manufacturer wins with its newest reading, the revision with its
/// decision.
///
/// The barrier is the hold of the catalog, as in the races above: the
/// first run stands at the door of its record write, the whole second
/// run lands in between with the newer listing, and the retry continues
/// after it. No sleep, no luck.
#[tokio::test]
async fn the_run_that_loses_the_race_does_not_mask_the_retirement_the_winner_saw() {
    // The upstream **mutates between the readings**: the page the racing
    // run sees is `active`, the page the run in between sees declares the
    // retirement. Three pages: the first one belongs to the run that
    // creates the record.
    let active =
        || vec![UpstreamRecord::of(SERVER, "2.0.0", true).with_updated_at("2026-11-01T00:00:00Z")];
    let retired = || {
        vec![
            UpstreamRecord::of(SERVER, "2.0.0", true)
                .with_status("deleted")
                .with_updated_at("2026-11-02T00:00:00Z"),
        ]
    };
    let upstream = the_scripted_upstream(vec![active(), active(), retired()], None).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    // A copy that is born stale: the runs rewrite the record, and the
    // rewrite is the write the race needs on the table.
    let plane = the_plane_with(&upstream, std::time::Duration::from_millis(1));
    let app = the_app_with_plane(plane, catalog.clone(), &dir);

    // The first run writes the record (active, pending) and the revision
    // approves it.
    the_sync(app.clone(), "{}").await;
    the_review(app.clone(), SERVER, "2.0.0", "approve").await;

    // The racing run: it reads the **older** listing and the approved
    // record, and it stands at the door of its write.
    let record_path = "records/io.modelcontextprotocol/filesystem/2.0.0.json";
    let (arrived, release) = catalog.hold_the_write_of(record_path);
    let runner = {
        let app = app.clone();
        tokio::spawn(async move { the_sync(app, "{}").await })
    };
    arrived.notified().await;

    // The run in between: it reads the listing that **retired** the
    // descriptor, it writes the record with the retirement (and the
    // approval it met, which is the approval of the revision), and it
    // completes.
    the_sync(app.clone(), "{}").await;

    // The door opens: the loser re-reads the record the winner left and
    // adopts it whole. There is nothing of its own left to add.
    release.notify_one();
    runner.await.expect("the racing run answers");

    // The retirement stands: the record says `deleted`, the approval of
    // the revision stands beside it, and the reading denies the
    // descriptor — retired beats approved, whatever the order was.
    let store = FileBlobStore::new(dir.path().join("cas")).expect("the store");
    let assets = catalog.the_assets(ACCOUNT, "mcp-mirror");
    let asset = assets
        .iter()
        .find(|asset| asset.asset_path == record_path)
        .expect("the record is there");
    let bytes = store.get(&asset.digest).await.expect("the record bytes");
    let record: Value = serde_json::from_slice(&bytes).expect("the record is a record");
    assert_eq!(
        record["provenance"]["status"],
        "deleted",
        "the retirement the winner saw is not masked by the older listing: {}",
        serde_json::to_string(&record).expect("the record")
    );
    assert_eq!(
        record["approval"]["state"], "approved",
        "the decision of the revision stands beside the retirement"
    );

    let detail = app
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/mcp/mirror/servers/io.modelcontextprotocol%2Ffilesystem/versions/2.0.0",
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(
        detail.status(),
        StatusCode::NOT_FOUND,
        "the reading denies a retired descriptor even when it is approved"
    );
    let listing = the_listing(app.clone(), "alice").await;
    assert!(
        listing["servers"]
            .as_array()
            .expect("the listing")
            .is_empty(),
        "nothing is served: the retirement stands"
    );
}

/// A decision of the revision that loses its race past **every** attempt
/// stands down with a `409` — and it leaves its trace in the trail,
/// exactly like a failed run of the synchronization leaves its own: an
/// administrative act that did not land is what the trail is for. The
/// laboratory exhausts the attempts with the resistance of the catalog:
/// every write of the record meets the typed refusal of the real store
/// (the pointer is not where the writer read it), attempt after attempt.
#[tokio::test]
async fn a_review_that_loses_its_race_past_every_attempt_leaves_its_trace() {
    let upstream = the_upstream(vec![UpstreamRecord::of(SERVER, "2.0.0", true)]).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let sink = Arc::new(hodei_artifacts_api::audit::InMemoryAuditSink::new());
    let app = the_app_with_audit_sink(the_plane(&upstream), catalog.clone(), &dir, sink.clone());

    // The record is there; the revision has something to decide on.
    the_sync(app.clone(), "{}").await;

    // The resistance: every write of the record fails, and the revision
    // runs out of attempts. The answer is the `409` of a writer that
    // stands down instead of overwriting whatever keeps beating it.
    let record_path = "records/io.modelcontextprotocol/filesystem/2.0.0.json";
    catalog.resist_the_write_of(record_path);
    let response = app
        .clone()
        .oneshot(request(
            "PUT",
            &format!(
                "/api/v1/mcp/mirror/descriptors/{}/versions/2.0.0",
                SERVER.replace('/', "%2F")
            ),
            Some("alice"),
            Some(r#"{"decision":"approve"}"#),
        ))
        .await
        .expect("the response");
    assert_eq!(
        response.status(),
        StatusCode::CONFLICT,
        "a decision that lost its race past every attempt stands down"
    );
    catalog.allow_the_write_of();

    // And the trail says so: one act of the revision, denied, on the
    // descriptor it was deciding on.
    let events = sink.events();
    let review_events: Vec<_> = events
        .iter()
        .filter(|event| event.action == "mcp.mirror.review")
        .collect();
    assert_eq!(
        review_events.len(),
        1,
        "the revision that did not land is recorded once: {:?}",
        review_events
            .iter()
            .map(|event| event.result)
            .collect::<Vec<_>>()
    );
    assert!(
        matches!(
            review_events[0].result,
            hodei_artifacts_api::audit::AuditResult::Denied
        ),
        "the act that did not land is denied in the trail"
    );
    assert_eq!(
        review_events[0].resource, SERVER,
        "the trail names the descriptor"
    );
}

// ---------------------------------------------------------------------------
// The causal order of the upstream (HSP-393, F01 and F02)
// ---------------------------------------------------------------------------

/// The interleaving the external audit **deduced** (HSP-393, F01): the run
/// that writes **last** read the upstream **before** the other one did —
/// the listing it received is the older one, the answer of a lagging
/// replica behind the upstream. The local moment cannot decide which
/// reading is the newer one: `retrieved_at` is the moment each run built
/// its record, and the run that read **earlier** can still build **later**
/// — it was just held longer in between. With the freshness of the retry
/// taken from the local retrieval moment, the stale page wins the retry
/// and a retirement the newer reader saw is **masked** behind `active`
/// again: approved and active, the descriptor is served as if the
/// upstream had never retired it.
///
/// The barrier is the hold of the catalog, as in the races above: the run
/// that saw the retirement stands at the door of its record write, the
/// run with the stale page lands whole in between, and the retry
/// continues after it. No sleep, no luck.
///
/// **This test is the reproduction of the gap, not the delivery**: on the
/// code without the fix it is red, and it is the evidence that the
/// interleaving is real and deterministic.
#[tokio::test]
async fn the_run_that_wrote_last_but_read_earlier_does_not_mask_the_retirement() {
    // The upstream answers from two replicas: the one the held run reads
    // has the retirement; the one the run in between reads still lags
    // behind, with the descriptor `active` at an older revision.
    let lagging =
        || vec![UpstreamRecord::of(SERVER, "2.0.0", true).with_updated_at("2026-11-01T00:00:00Z")];
    let retired = || {
        vec![
            UpstreamRecord::of(SERVER, "2.0.0", true)
                .with_status("deleted")
                .with_updated_at("2026-11-02T00:00:00Z"),
        ]
    };
    // Request 1 creates the record; request 2 (the held run) sees the
    // retirement; request 3 (the run in between) sees the stale page.
    let upstream = the_scripted_upstream(vec![lagging(), retired(), lagging()], None).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    // A copy that is born stale: the runs rewrite the record, and the
    // rewrite is the write the race needs on the table.
    let plane = the_plane_with(&upstream, std::time::Duration::from_millis(1));
    let app = the_app_with_plane(plane, catalog.clone(), &dir);

    // The record starts its life: the first run writes it (active,
    // pending) and the revision approves it.
    the_sync(app.clone(), "{}").await;
    the_review(app.clone(), SERVER, "2.0.0", "approve").await;

    // The held run: it reads the listing that **retired** the descriptor,
    // and it stands at the door of its record write.
    let record_path = "records/io.modelcontextprotocol/filesystem/2.0.0.json";
    let (arrived, release) = catalog.hold_the_write_of(record_path);
    let runner = {
        let app = app.clone();
        tokio::spawn(async move { the_sync(app, "{}").await })
    };
    arrived.notified().await;

    // The run in between reads the **older** page, builds its record
    // afterwards — on the local clock its retrieval moment is the later
    // one — and its write lands whole.
    the_sync(app.clone(), "{}").await;

    // The door opens: the held run retries. The revision of the
    // manufacturer decides, not the local clock: the retirement it read
    // is a newer revision of the upstream than the stale page the run in
    // between wrote, and it stands.
    release.notify_one();
    runner.await.expect("the held run answers");

    let store = FileBlobStore::new(dir.path().join("cas")).expect("the store");
    let assets = catalog.the_assets(ACCOUNT, "mcp-mirror");
    let asset = assets
        .iter()
        .find(|asset| asset.asset_path == record_path)
        .expect("the record is there");
    let bytes = store.get(&asset.digest).await.expect("the record bytes");
    let record: Value = serde_json::from_slice(&bytes).expect("the record is a record");
    assert_eq!(
        record["provenance"]["status"],
        "deleted",
        "the retirement the earlier reader saw is not masked by the stale page: {}",
        serde_json::to_string(&record).expect("the record")
    );

    let detail = app
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/mcp/mirror/servers/io.modelcontextprotocol%2Ffilesystem/versions/2.0.0",
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(
        detail.status(),
        StatusCode::NOT_FOUND,
        "the reading denies the retired descriptor"
    );
}

/// The checkpoint of the synchronization (HSP-393, F02): a run that stops
/// at its page limit has already **observed** moments of the upstream, and
/// the run that resumes reads the **rest** of the listing — the pages the
/// cut run read are not read again. What the cut run observed is
/// conserved in the state, so the completed run leaves behind the
/// **greatest** moment any run saw, and the run that follows does not ask
/// the upstream for what another run already saw.
///
/// The first page of the laboratory is the one that moved **last**: its
/// moment is the greatest of the listing, and only a checkpoint can keep
/// it — the resumed run never sees that page again.
///
/// **This test is the reproduction of the gap, not the delivery**: on the
/// code without the fix it is red, and it is the evidence that the
/// observed maximum is lost on resumption.
#[tokio::test]
async fn a_resumed_run_does_not_lose_the_greatest_moment_it_observed() {
    // The first record of the listing moved **after** the second one.
    let records = vec![
        UpstreamRecord::of(EXTERNAL, "1.0.0", false).with_updated_at("2026-11-05T00:00:00Z"),
        UpstreamRecord::of(SERVER, "2.0.0", true).with_updated_at("2026-11-01T00:00:00Z"),
    ];
    let upstream = the_upstream(records).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app_with_plane(
        the_plane_with_page_limit(&upstream, 1),
        catalog.clone(),
        &dir,
    );

    // The greatest moment, as the answer carries it.
    let the_moment = |value: &Value| {
        chrono::DateTime::parse_from_rfc3339(value.as_str().expect("the moment"))
            .expect("the moment parses")
            .to_rfc3339()
    };

    // The cut run: one page — the one that carries the greatest moment —
    // and it stops at its limit. The filter of the next run stays where
    // it was (the run did not complete).
    let cut = the_sync(app.clone(), r#"{"max_pages":1}"#).await;
    assert_eq!(
        cut["report"]["completed"], false,
        "the run stops at its limit"
    );

    // The resumed run continues from the cursor and reaches the end: it
    // never sees the first page again. What it leaves behind is the
    // greatest moment ANY run observed, not just the ones it read.
    let resumed = the_sync(app.clone(), "{}").await;
    assert_eq!(
        resumed["report"]["completed"], true,
        "the run reaches the end"
    );
    assert_eq!(
        the_moment(&resumed["report"]["watermark"]),
        "2026-11-05T00:00:00+00:00",
        "the greatest moment the cut run observed is not lost: {:?}",
        resumed["report"]
    );

    // The run that follows asks the upstream with what no run has to read
    // again: the first page of the listing stays behind it.
    let next = the_sync(app.clone(), "{}").await;
    assert_eq!(
        the_moment(&next["report"]["updated_since"]),
        "2026-11-05T00:00:00+00:00",
        "the confirmed filter carries the greatest moment observed: {:?}",
        next["report"]
    );

    // And the cut run said what it had observed: the checkpoint is part
    // of the story its report tells.
    assert_eq!(
        the_moment(&cut["report"]["observed_watermark"]),
        "2026-11-05T00:00:00+00:00",
        "the cut run leaves its checkpoint behind: {:?}",
        cut["report"]
    );

    // The run that follows asks the upstream with what no run has to read
    // again: the first page of the listing stays behind it.
    let next = the_sync(app.clone(), "{}").await;
    assert_eq!(
        the_moment(&next["report"]["updated_since"]),
        "2026-11-05T00:00:00+00:00",
        "the confirmed filter carries the greatest moment observed: {:?}",
        next["report"]
    );
}
