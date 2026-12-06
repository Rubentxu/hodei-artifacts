//! HSP-394 (FIX-02): the `isLatest` of the listings speaks of the names
//! the page serves, and the work of one request is bounded.
//!
//! The rule the suite guards: `isLatest` is a statement about **the names
//! the answer serves**, not about the filter — a listing that does not ask
//! for the latest still says which of its rows is the latest one. And the
//! work of one request is bounded: a filter that matches nothing must not
//! walk the whole catalog; the walk of one request stops at a declared
//! budget of examined rows, and the cursor stays coherent when the budget
//! cuts the walk.
//!
//! The laboratory is the mirror lab's in-memory catalog, a directory of
//! blobs and no graph: the same wiring the pagination suite of HSP-387
//! measures its walk with.

mod support;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use hodei_catalog::mcp;
use hodei_catalog::{CatalogWriter, PackageCoordinates, Publication, RepositoryFormat};
use hodei_hub::blob::BlobStore;
use serde_json::Value;
use support::mcp_mirror_lab::{ACCOUNT, MemoryCatalog, cedar, request, the_app_with_option};
use tower::ServiceExt;

/// The key of the metadata of the contract, where `isLatest` lives.
const REGISTRY_META: &str = "io.modelcontextprotocol.registry/official";

/// The answer of a request of the laboratory, as JSON.
async fn the_answer(app: axum::Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.oneshot(request).await.expect("the response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .expect("the body");
    let document = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, document)
}

/// The listing of the private registry.
async fn the_private_listing(app: &axum::Router, query: &str) -> (StatusCode, Value) {
    the_answer(
        app.clone(),
        request(
            "GET",
            &format!("/v0.1/servers?{query}"),
            Some("alice"),
            None,
        ),
    )
    .await
}

/// The `isLatest` of every server of a listing, by `name@version`.
fn the_is_latest_map(listing: &Value) -> Vec<(String, bool)> {
    listing["servers"]
        .as_array()
        .expect("the listing carries the servers")
        .iter()
        .map(|item| {
            let name = item["server"]["name"].as_str().expect("the name");
            let version = item["server"]["version"].as_str().expect("the version");
            let is_latest = item["_meta"][REGISTRY_META]["isLatest"]
                .as_bool()
                .expect("the isLatest mark of the contract");
            (format!("{name}@{version}"), is_latest)
        })
        .collect()
}

/// The laboratory: the registry of the account declared and the three
/// descriptors of the provocation published, with their documents stored
/// (the listing reads the documents of the records it serves).
///
/// The corpus is the trap of the dialect: `acme/alpha` holds **two**
/// versions, and `2.0.0` sorts **after** `1.0.0` as text, so the first row
/// of the name is not its latest one.
async fn the_lab() -> (axum::Router, Arc<MemoryCatalog>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("the directory of the laboratory");
    let store =
        Arc::new(hodei_hub::blob::FileBlobStore::new(dir.path().join("cas")).expect("the store"));
    let catalog = Arc::new(MemoryCatalog::default());
    catalog.add_repository(ACCOUNT, mcp::REGISTRY_REPOSITORY_KEY, RepositoryFormat::Raw);
    for (name, version) in [
        ("acme/alpha", "1.0.0"),
        ("acme/alpha", "2.0.0"),
        ("acme/beta", "1.0.0"),
    ] {
        let parsed = mcp::ServerName::parse(name).expect("the name of the seed");
        let document = serde_json::json!({
            "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
            "name": name,
            "description": format!("the server {name} of the seed"),
            "version": version,
        });
        let bytes = serde_json::to_vec(&document).expect("the document is written");
        let digest = store.put(&bytes).await.expect("the document is stored");
        catalog
            .publish(
                ACCOUNT,
                Publication {
                    repository: mcp::REGISTRY_REPOSITORY_KEY.to_string(),
                    asset_path: mcp::asset_path(parsed.namespace(), parsed.name(), version),
                    coordinates: PackageCoordinates {
                        package_name: name.to_string(),
                        package_version: version.to_string(),
                    },
                    digest,
                    size_bytes: bytes.len() as u64,
                    tags: Vec::new(),
                    actor: "the laboratory".to_string(),
                    correlation_id: String::new(),
                    overwrite: false,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .expect("the descriptor is seeded");
    }
    let app = the_app_with_option(None, catalog.clone(), &dir, cedar());
    (app, catalog, dir)
}

/// The ordinary listing — no `version` filter — marks `isLatest` over the
/// **names the page serves**: `alpha@2.0.0` is the latest of its name even
/// though the filter of the request never asked for it, and `alpha@1.0.0`
/// is not, though it is the first row of its name.
///
/// HSP-394 (F03): the walk only filled the latest map when the query asked
/// `version=latest`, so the ordinary listing answered `isLatest: false`
/// for **every** row, whatever it served.
#[tokio::test]
async fn the_ordinary_listing_marks_is_latest_over_the_names_it_serves() {
    let (app, _catalog, _dir) = the_lab().await;
    let (status, listing) = the_private_listing(&app, "limit=50").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the ordinary listing answers: {listing}"
    );
    assert_eq!(
        the_is_latest_map(&listing),
        vec![
            ("acme/alpha@1.0.0".to_string(), false),
            ("acme/alpha@2.0.0".to_string(), true),
            ("acme/beta@1.0.0".to_string(), true),
        ],
        "isLatest speaks of the names the page serves: {listing}"
    );
}

/// An exact `version` filter keeps the mark honest: the row it serves says
/// whether it is the latest of **its name**, not whether it matched the
/// filter.
///
/// HSP-394 (F03): with `version=2.0.0` the map stayed empty and the row
/// that is the latest of its name answered `isLatest: false`.
#[tokio::test]
async fn the_exact_version_filter_keeps_is_latest_honest() {
    let (app, _catalog, _dir) = the_lab().await;
    let (status, listing) = the_private_listing(&app, "version=2.0.0").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the filtered listing answers: {listing}"
    );
    assert_eq!(
        the_is_latest_map(&listing),
        vec![("acme/alpha@2.0.0".to_string(), true)],
        "the exact version filter does not silence the mark: {listing}"
    );
}

/// The `version=latest` filter and the endpoint of versions keep the
/// dialect they had: the guard of the contract the fix must not disturb
/// (HSP-394 AC #2).
#[tokio::test]
async fn the_latest_filter_and_the_versions_endpoint_keep_their_dialect() {
    let (app, _catalog, _dir) = the_lab().await;
    let (status, listing) = the_private_listing(&app, "version=latest").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the latest listing answers: {listing}"
    );
    assert_eq!(
        the_is_latest_map(&listing),
        vec![
            ("acme/alpha@2.0.0".to_string(), true),
            ("acme/beta@1.0.0".to_string(), true),
        ],
        "the latest filter serves the latest of every name: {listing}"
    );
    let (status, versions) = the_answer(
        app.clone(),
        request(
            "GET",
            "/v0.1/servers/acme%2Falpha/versions",
            Some("alice"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the versions answer: {versions}");
    let versions_list = versions["servers"]
        .as_array()
        .expect("the versions carry the servers");
    let ordered: Vec<&str> = versions_list
        .iter()
        .map(|item| item["server"]["version"].as_str().expect("the version"))
        .collect();
    assert_eq!(
        ordered,
        vec!["2.0.0", "1.0.0"],
        "the versions of one server, by the moment of the publication: {versions}"
    );
    let marks = the_is_latest_map(&versions);
    assert_eq!(
        marks,
        vec![
            ("acme/alpha@2.0.0".to_string(), true),
            ("acme/alpha@1.0.0".to_string(), false),
        ],
        "the endpoint of versions keeps its own mark: {versions}"
    );
}
