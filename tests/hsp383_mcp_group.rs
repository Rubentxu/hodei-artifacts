//! HSP-383: the group of the MCP catalogs.
//!
//! What is measured here is the **group**: the view that reads the two
//! catalogs of the account — the private descriptor registry and the
//! mirror of the upstream registry — as one listing, through the **same
//! dialect** the contract already speaks. It is not another discovery
//! service: the same paths, the same operations, read through a
//! composite catalog.
//!
//! The oracle is the one of the statement: the fixture of the registry
//! and the consumer of the API, the **two catalogs**, the **collision**
//! and the **permission denied**, and the **deterministic pagination**.
//!
//! The group is a repository of the account: a raw one in the `group`
//! modality whose members are the two catalogs, in the order of the
//! precedence. The walk is the one the group repositories already
//! follow: a member the actor cannot read is omitted without saying
//! whether it exists, and the group grants nothing the direct path
//! would refuse.

use std::sync::Arc;

use axum::http::StatusCode;
use hodei_catalog::{CatalogWriter, PackageCoordinates, Publication, RepositoryFormat};
use hodei_hub::blob::{BlobStore, FileBlobStore};
use serde_json::{Value, json};
use tower::ServiceExt;

mod support;

use support::mcp_mirror_lab::{
    ACCOUNT, MemoryCatalog, PUBLIC_BASE_URL, UpstreamRecord, cedar_of, request, the_app_with,
    the_upstream,
};

// ---------------------------------------------------------------------------
// The fixture: two catalogs, one group
// ---------------------------------------------------------------------------

/// The server that only the mirror holds.
const MIRRORED: &str = "io.modelcontextprotocol/filesystem";

/// The server of the **collision**: the private registry and the mirror
/// hold the same name and version with different content.
const COLLISION: &str = "acme/weather";

/// A server of the mirror that fills the pages of the listing.
const EXTRA: &str = "io.modelcontextprotocol/extra";

/// A server that only the private registry holds.
const PRIVATE: &str = "acme/own";

/// The key of the group repository of the laboratory.
const GROUP: &str = "mcp-group";

/// The tarball of the package the mirror's descriptor points at.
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
/// The mirror brings three descriptors: the one whose package this
/// deployment hosts, the one that collides with the private registry,
/// and one more to fill the pages.
fn the_upstream_records() -> Vec<UpstreamRecord> {
    vec![
        UpstreamRecord::of(MIRRORED, "2.0.0", true).with_packages(json!([{
            "registryType": "npm",
            "registryBaseUrl": format!("{PUBLIC_BASE_URL}/npm/npm-packages"),
            "identifier": "weather-mcp",
            "version": "1.0.0",
            "fileSha256": the_tarball_digest(),
            "transport": { "type": "stdio" }
        }])),
        UpstreamRecord::of(COLLISION, "1.0.0", false),
        UpstreamRecord::of(EXTRA, "0.3.0", false),
    ]
}

/// The descriptor of a server, as it is published to the private
/// registry. The description is the one the registry composes: the
/// publication profile is closed.
fn the_descriptor(name: &str, version: &str) -> Value {
    json!({
        "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
        "name": name,
        "description": hodei_catalog::mcp::profile::the_description(name),
        "version": version,
        "remotes": [{ "type": "streamable-http", "url": "https://weather.example.com/mcp" }]
    })
}

/// The catalog of the laboratory: the repository of the package the
/// mirror's descriptor points at, with its blob and its row.
async fn the_catalog(catalog: &Arc<MemoryCatalog>, dir: &tempfile::TempDir) {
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
                actor: "the laboratory".to_string(),
                correlation_id: String::new(),
                overwrite: false,
                precondition: None,
                subject: None,
            },
        )
        .await
        .expect("the package is published");
}

/// The policy of a principal that may do the administration of the
/// account: the publication, the creation of repositories, the reads.
fn the_policy_of_an_administrator() -> String {
    format!(
        r#"permit(
        principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/alice",
        action in [Admin::Action::"AccessAdminApi", Artifacts::Action::"CreateRepository", Artifacts::Action::"DownloadAsset", Artifacts::Action::"UploadAsset"],
        resource
    );"#
    )
}

/// The policy of a principal that reads the group and the private
/// registry, and **not** the mirror. What the walk cannot read, the
/// listing cannot name.
fn the_policy_of_a_partial_reader() -> String {
    format!(
        r#"permit(
        principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/alice",
        action in [Admin::Action::"AccessAdminApi", Artifacts::Action::"CreateRepository", Artifacts::Action::"DownloadAsset", Artifacts::Action::"UploadAsset"],
        resource
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/bob",
        action == Artifacts::Action::"DownloadAsset",
        resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:{ACCOUNT}:repository/{GROUP}"
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/bob",
        action == Artifacts::Action::"DownloadAsset",
        resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:{ACCOUNT}:repository/mcp-registry"
    );"#
    )
}

/// The body of a publication, as the publication path asks for it.
fn the_publication(name: &str, version: &str) -> String {
    the_descriptor(name, version).to_string()
}

/// Runs the synchronization of the mirror.
async fn the_sync(app: axum::Router, body: &str) -> Value {
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/mcp/mirror/sync",
            Some("alice"),
            Some(body),
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK, "the sync answers");
    let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("the body");
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// Records a revision of a mirrored descriptor: `approve` or `revoke`.
async fn the_revision(app: axum::Router, name: &str, version: &str, decision: &str) {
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
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the revision of {name} answers"
    );
}

/// Approves a mirrored descriptor.
async fn the_review(app: axum::Router, name: &str, version: &str) {
    the_revision(app, name, version, "approve").await;
}

/// Publishes one version of one server to the private registry.
async fn the_publish(app: axum::Router, name: &str, version: &str) {
    let body = the_publication(name, version);
    let response = app
        .clone()
        .oneshot(request(
            "PUT",
            &format!(
                "/api/v1/mcp/servers/{}/versions/{version}",
                name.replace('/', "%2F")
            ),
            Some("alice"),
            Some(&body),
        ))
        .await
        .expect("the response");
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "the publication of {name}@{version} answers"
    );
}

/// Declares the group of the laboratory: the private registry first, the
/// mirror second.
async fn the_group(app: axum::Router) {
    the_group_named(app, GROUP, &["mcp-registry", "mcp-mirror"]).await;
}

/// Declares a group with the key and the members it is given, in the
/// order of the precedence.
async fn the_group_named(app: axum::Router, key: &str, members: &[&str]) {
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            Some("alice"),
            Some(
                &json!({
                    "name": key,
                    "format": "raw",
                    "mode": "group",
                    "settings": { "group": { "members": members } }
                })
                .to_string(),
            ),
        ))
        .await
        .expect("the response");
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "the group of the catalogs is declared"
    );
}

/// Puts the laboratory in motion: the two catalogs exist, the mirror's
/// records are approved, the private descriptors are published, and the
/// group is declared.
///
/// The directory comes back with the application: the content store
/// holds its bytes, and a directory that is dropped is a store that no
/// longer holds anything.
async fn the_lab(policy: &str) -> (axum::Router, tempfile::TempDir) {
    let upstream = the_upstream(the_upstream_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app_with(&upstream, catalog.clone(), &dir, cedar_of(policy), true);
    the_sync(app.clone(), "{}").await;
    for (name, version) in [(MIRRORED, "2.0.0"), (COLLISION, "1.0.0"), (EXTRA, "0.3.0")] {
        the_review(app.clone(), name, version).await;
    }
    the_publish(app.clone(), PRIVATE, "1.0.0").await;
    the_publish(app.clone(), COLLISION, "1.0.0").await;
    the_group(app.clone()).await;
    (app, dir)
}

/// The laboratory with the copies **pending**: the synchronization ran,
/// and nobody revised what it brought. The directory comes back with the
/// application, for the same reason the other laboratory gives it back.
async fn the_lab_without_the_revision(policy: &str) -> (axum::Router, tempfile::TempDir) {
    let upstream = the_upstream(the_upstream_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app_with(&upstream, catalog.clone(), &dir, cedar_of(policy), true);
    the_sync(app.clone(), "{}").await;
    the_publish(app.clone(), PRIVATE, "1.0.0").await;
    the_publish(app.clone(), COLLISION, "1.0.0").await;
    the_group(app.clone()).await;
    (app, dir)
}

/// The policy of a principal that reads the group and the **mirror**,
/// and not the private registry: the partial reader the other way
/// round.
fn the_policy_of_a_mirror_reader() -> String {
    format!(
        r#"permit(
        principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/alice",
        action in [Admin::Action::"AccessAdminApi", Artifacts::Action::"CreateRepository", Artifacts::Action::"DownloadAsset", Artifacts::Action::"UploadAsset"],
        resource
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/bob",
        action == Artifacts::Action::"DownloadAsset",
        resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:{ACCOUNT}:repository/{GROUP}"
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/bob",
        action == Artifacts::Action::"DownloadAsset",
        resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:{ACCOUNT}:repository/mcp-mirror"
    );"#
    )
}

/// The body of an answer.
async fn the_body(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("the body");
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// The listing of the group.
async fn the_group_listing(app: axum::Router, query: &str, token: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            &format!("/v0.1/servers?{query}"),
            Some(token),
            None,
        ))
        .await
        .expect("the response");
    let status = response.status();
    (status, the_body(response).await)
}

/// The names of the servers of a listing, in the order they came.
fn the_names(listing: &Value) -> Vec<String> {
    listing["servers"]
        .as_array()
        .expect("the listing carries the servers")
        .iter()
        .map(|item| {
            item["server"]["name"]
                .as_str()
                .expect("the name of the server")
                .to_string()
        })
        .collect()
}

// ---------------------------------------------------------------------------
// AC#1: the listing combines the two catalogs, with the origin kept
// ---------------------------------------------------------------------------

/// The listing of the group is the union of the two catalogs, and every
/// descriptor says where it came from: the identity of a descriptor of
/// the group is its name, its version **and its origin**.
#[tokio::test]
async fn the_group_lists_the_union_of_the_two_catalogs_with_the_origin_of_each_one() {
    let (app, _dir) = the_lab(&the_policy_of_an_administrator()).await;
    let (status, listing) = the_group_listing(app, "catalog=mcp-group", "alice").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the group listing answers: {listing}"
    );
    assert_eq!(
        the_names(&listing),
        vec![
            "acme/own".to_string(),
            "acme/weather".to_string(),
            "io.modelcontextprotocol/extra".to_string(),
            "io.modelcontextprotocol/filesystem".to_string(),
        ],
        "the union of the two catalogs, in the order of the contract"
    );

    // The origin of each one: the private ones come from the private
    // registry, and the mirrored ones say which upstream they were read
    // from.
    let servers = listing["servers"].as_array().expect("the servers");
    assert_eq!(servers[0]["origin"], json!({ "catalog": "private" }));
    assert_eq!(servers[1]["origin"], json!({ "catalog": "private" }));
    assert_eq!(
        servers[2]["origin"],
        json!({ "catalog": "mirrored", "upstream_id": "official" })
    );
    assert_eq!(
        servers[3]["origin"],
        json!({ "catalog": "mirrored", "upstream_id": "official" })
    );

    // The document of a mirrored descriptor is the **manufacturer's**,
    // verbatim: the group does not rewrite it either.
    assert_eq!(
        servers[3]["server"]["description"],
        json!(format!("the server {MIRRORED} of the manufacturer")),
        "the mirrored document is the manufacturer's"
    );
}

/// The listing without the parameter is the one it has always been: the
/// private registry only, with no origin and no collision in the answer.
#[tokio::test]
async fn the_listing_without_the_catalog_parameter_is_the_private_registry_of_always() {
    let (app, _dir) = the_lab(&the_policy_of_an_administrator()).await;
    let (status, listing) = the_group_listing(app, "", "alice").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        the_names(&listing),
        vec!["acme/own".to_string(), "acme/weather".to_string()],
        "the private registry only"
    );
    let servers = listing["servers"].as_array().expect("the servers");
    for item in servers {
        assert!(
            item.get("origin").is_none(),
            "the private listing says nothing of origins"
        );
        assert!(
            item.get("collision").is_none(),
            "the private listing says nothing of collisions"
        );
    }
}

/// A key that does not name a group of the catalogs is a catalog that
/// holds nothing, and the answer does not say whether the key exists: a
/// repository of another modality and a ghost answer the same.
#[tokio::test]
async fn a_key_that_is_not_a_group_of_catalogs_is_an_empty_listing() {
    let (app, _dir) = the_lab(&the_policy_of_an_administrator()).await;
    for key in ["npm-packages", "mcp-mirror", "ghost"] {
        let (status, listing) =
            the_group_listing(app.clone(), &format!("catalog={key}"), "alice").await;
        assert_eq!(status, StatusCode::OK, "{key}");
        assert_eq!(
            listing["metadata"]["count"], 0,
            "{key} holds nothing as a group of catalogs"
        );
        assert!(
            listing["servers"]
                .as_array()
                .expect("the servers")
                .is_empty(),
            "{key} names nothing"
        );
    }
}

// ---------------------------------------------------------------------------
// AC#1: the collision is identified, and the transports are not mixed
// ---------------------------------------------------------------------------

/// The private registry and the mirror hold the same name and version
/// with different content: the group serves the one the precedence
/// serves (the private registry comes first), and it **says** so: the
/// collision is in the answer, with the origin served and the origin
/// kept out.
#[tokio::test]
async fn the_collision_is_served_by_the_precedence_and_identified_in_the_answer() {
    let (app, _dir) = the_lab(&the_policy_of_an_administrator()).await;
    let (_, listing) = the_group_listing(app.clone(), "catalog=mcp-group", "alice").await;
    let servers = listing["servers"].as_array().expect("the servers");
    let weather = servers
        .iter()
        .find(|item| item["server"]["name"] == "acme/weather")
        .expect("the descriptor of the collision");
    assert_eq!(
        weather["origin"],
        json!({ "catalog": "private" }),
        "the first member of the group serves the coordinates"
    );
    assert_eq!(
        weather["collision"],
        json!({
            "name": COLLISION,
            "version": "1.0.0",
            "served": { "catalog": "private" },
            "kept_out": [{ "catalog": "mirrored", "upstream_id": "official" }],
        }),
        "the collision is identified, not resolved in silence"
    );

    // The same identification, in the query of one version.
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            &format!("/v0.1/servers/acme%2Fweather/versions/1.0.0?catalog={GROUP}"),
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let detail = the_body(response).await;
    assert_eq!(
        detail["collision"]["kept_out"][0]["catalog"],
        json!("mirrored"),
        "the query of the version identifies the collision too"
    );
}

/// The group does not mix transports: the document served is the
/// winner's document verbatim, and the packages of the one kept out are
/// nowhere in the answer.
#[tokio::test]
async fn the_served_document_is_the_winners_and_nothing_of_the_kept_out_is_mixed() {
    let (app, _dir) = the_lab(&the_policy_of_an_administrator()).await;
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            &format!("/v0.1/servers/acme%2Fweather/versions/1.0.0?catalog={GROUP}"),
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let detail = the_body(response).await;
    assert_eq!(
        detail["server"]["description"],
        json!(hodei_catalog::mcp::profile::the_description(COLLISION)),
        "the document is the one the private registry composed"
    );
    assert_eq!(
        detail["server"]["packages"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0),
        0,
        "the packages of the descriptor kept out are not mixed in: the mirror's \
         descriptor carries none, and the answer carries none either"
    );

    // And the same, on the view of Hodei: the resolution says what the
    // served document points at, and nothing of the other one.
    let response = app
        .oneshot(request(
            "GET",
            &format!("/api/v1/mcp/servers/acme%2Fweather/versions/1.0.0?catalog={GROUP}"),
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let view = the_body(response).await;
    assert_eq!(
        view["origin"],
        json!({ "catalog": "private" }),
        "the view of Hodei says where the descriptor came from"
    );
    assert_eq!(
        view["collision"]["kept_out"][0]["catalog"],
        json!("mirrored")
    );
}

// ---------------------------------------------------------------------------
// AC#1: who cannot read a member, cannot see its names
// ---------------------------------------------------------------------------

/// A principal that may read the group and the private registry, but not
/// the mirror, sees only the private descriptors: the member it cannot
/// read is omitted from the walk without saying whether it exists, and
/// its names never reach the listing.
#[tokio::test]
async fn the_names_of_the_member_nobody_can_read_are_not_in_the_listing() {
    let (app, _dir) = the_lab(&the_policy_of_a_partial_reader()).await;
    let (status, listing) = the_group_listing(app, "catalog=mcp-group", "bob").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "bob may read the group and the private registry"
    );
    assert_eq!(
        the_names(&listing),
        vec!["acme/own".to_string(), "acme/weather".to_string()],
        "only the names of the member bob can read"
    );
    assert!(
        the_names(&listing)
            .iter()
            .all(|name| !name.starts_with("io.modelcontextprotocol/")),
        "the names of the mirror are not in the listing, not even as kept out"
    );
    assert!(
        listing["servers"]
            .as_array()
            .expect("the servers")
            .iter()
            .all(|item| item.get("collision").is_none()),
        "a collision with a member bob cannot read is not identified either:          naming it would say the member is there"
    );
}

/// A principal that cannot read the group at all is refused, with the
/// same refusal the read of any repository applies.
#[tokio::test]
async fn the_read_of_the_group_without_the_permission_is_denied() {
    let (app, _dir) = the_lab(&the_policy_of_an_administrator()).await;
    let response = app
        .oneshot(request(
            "GET",
            &format!("/v0.1/servers?catalog={GROUP}"),
            Some("bob"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "the permission to read the group is denied"
    );
}

// ---------------------------------------------------------------------------
// AC#1: the pagination is deterministic
// ---------------------------------------------------------------------------

/// The pagination of the group is the pagination of the contract: the
/// cursor walks the union without repeats, two pages of the same query
/// are the same pages, and the page says where it ends.
#[tokio::test]
async fn the_pagination_of_the_group_is_deterministic_and_without_repeats() {
    let (app, _dir) = the_lab(&the_policy_of_an_administrator()).await;
    let (status, first) =
        the_group_listing(app.clone(), "catalog=mcp-group&limit=2", "alice").await;
    assert_eq!(status, StatusCode::OK);
    let first_names = the_names(&first);
    assert_eq!(first_names.len(), 2, "the page holds what it was asked");
    let cursor = first["metadata"]["nextCursor"]
        .as_str()
        .expect("the page says there is more")
        .to_string();

    // Two readings of the same query give the same answer: the
    // precedence of the members decides, not the moment of the reading.
    let (_, again) = the_group_listing(app.clone(), "catalog=mcp-group&limit=2", "alice").await;
    assert_eq!(again, first, "the same query answers the same page");

    let (status, second) = the_group_listing(
        app.clone(),
        &format!("catalog=mcp-group&limit=2&cursor={cursor}"),
        "alice",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let second_names = the_names(&second);
    assert_eq!(second_names.len(), 2, "the second page brings the rest");
    for name in &second_names {
        assert!(
            !first_names.contains(name),
            "the cursor does not repeat what the page before served"
        );
    }
    assert!(
        second["metadata"].get("nextCursor").is_none(),
        "the union is walked to its end"
    );
    let mut seen = first_names;
    seen.extend(second_names);
    seen.sort();
    assert_eq!(
        seen,
        vec![
            "acme/own".to_string(),
            "acme/weather".to_string(),
            "io.modelcontextprotocol/extra".to_string(),
            "io.modelcontextprotocol/filesystem".to_string(),
        ],
        "the two pages walk the whole union"
    );
}

/// The query of the versions of one server and of one version, through
/// the group: the same dialect, the union of the two catalogs.
#[tokio::test]
async fn the_versions_of_one_server_come_from_the_group() {
    let (app, _dir) = the_lab(&the_policy_of_an_administrator()).await;
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            &format!("/v0.1/servers/acme%2Fweather/versions?catalog={GROUP}"),
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let versions = the_body(response).await;
    assert_eq!(versions["metadata"]["count"], 1, "one version, served once");
    assert_eq!(
        versions["servers"][0]["origin"],
        json!({ "catalog": "private" }),
        "the precedence serves the private registry"
    );

    // A server that only the mirror holds is found through the group.
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            &format!(
                "/v0.1/servers/io.modelcontextprotocol%2Ffilesystem/versions/latest?catalog={GROUP}"
            ),
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let detail = the_body(response).await;
    assert_eq!(
        detail["server"]["name"], MIRRORED,
        "the group answers for the descriptors of the mirror"
    );
    assert_eq!(
        detail["_meta"]["io.modelcontextprotocol.registry/official"]["status"],
        json!("active"),
        "the status of a mirrored descriptor is the one its upstream declares"
    );
    assert_eq!(
        detail["origin"],
        json!({ "catalog": "mirrored", "upstream_id": "official" })
    );

    // And a server that nobody holds is a `404`, like in any catalog.
    let response = app
        .oneshot(request(
            "GET",
            &format!("/v0.1/servers/acme%2Fghost/versions/1.0.0?catalog={GROUP}"),
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------
// AC#2: the origin is kept, the package is resolved, and nothing publishes
// ---------------------------------------------------------------------------

/// The view of a mirrored descriptor keeps its origin, its revision and
/// its references: who approved the copy, and what this deployment can
/// do with each package. The package that this deployment hosts is
/// resolved **from Hodei**, with its digest verified.
#[tokio::test]
async fn the_view_of_a_mirrored_descriptor_keeps_the_revision_and_resolves_the_package() {
    let (app, _dir) = the_lab(&the_policy_of_an_administrator()).await;
    let response = app
        .oneshot(request(
            "GET",
            &format!(
                "/api/v1/mcp/servers/io.modelcontextprotocol%2Ffilesystem/versions/2.0.0?catalog={GROUP}"
            ),
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let view = the_body(response).await;
    assert_eq!(
        view["origin"],
        json!({ "catalog": "mirrored", "upstream_id": "official" }),
        "the descriptor says it came from the mirror"
    );
    assert_eq!(
        view["revision"]["state"],
        json!("approved"),
        "the revision of the copy is kept"
    );
    assert_eq!(
        view["packages"][0]["state"]["kind"],
        json!("hosted"),
        "the state of the package is the one the mirror recorded"
    );
    assert_eq!(
        view["resolution"]["packages"][0]["hosting"]["kind"],
        json!("hosted"),
        "the package this deployment hosts is resolved from Hodei"
    );
    assert_eq!(
        view["resolution"]["packages"][0]["digest_verified"],
        json!(true),
        "the digest of what is stored is the one the descriptor declares"
    );
}

/// The group publishes nothing: the raw surface refuses the writes into
/// the group repository, exactly as it refuses them for any group, and
/// the MCP publication stays the only writer of the descriptors.
#[tokio::test]
async fn the_group_publishes_nothing() {
    let (app, _dir) = the_lab(&the_policy_of_an_administrator()).await;
    let response = app
        .oneshot(request(
            "PUT",
            &format!("/repository/{GROUP}/servers/acme/weather/1.0.0/server.json"),
            Some("alice"),
            Some("{}"),
        ))
        .await
        .expect("the response");
    assert_eq!(
        response.status(),
        StatusCode::METHOD_NOT_ALLOWED,
        "a group does not accept uploads: the group of the catalogs neither"
    );
}

// ---------------------------------------------------------------------------
// AC#3: the group is a view, not a binary repository format
// ---------------------------------------------------------------------------

/// The capabilities keep saying that MCP is a **catalog type** — a
/// profile, not a format — and no format appears for the group: the UI
/// that reads the matrix never counts the group as a new binary
/// repository, and the package state it shows is the one the view of a
/// descriptor answers.
#[tokio::test]
async fn the_capabilities_count_the_catalog_type_and_not_a_new_format_for_the_group() {
    let (app, _dir) = the_lab(&the_policy_of_an_administrator()).await;
    let response = app
        .oneshot(request("GET", "/api/v1/capabilities", Some("alice"), None))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let capabilities = the_body(response).await;

    // The catalog type: the profile of the descriptor registry, with the
    // composition of the group being a property of the same profile.
    let profiles = capabilities["profiles"]
        .as_array()
        .expect("the profiles are declared");
    let profile = profiles
        .iter()
        .find(|profile| profile["name"] == "mcp-descriptor-registry")
        .expect("the descriptor registry is a profile of the deployment");
    assert_eq!(profile["kind"], json!("descriptor_registry"));

    // And the matrix has no format for it: no format names the MCP
    // catalogs, because the group is not a repository format.
    let formats = capabilities["declared_formats"]
        .as_array()
        .expect("the matrix is declared");
    for format in formats {
        let name = format["name"].as_str().expect("the name of the format");
        assert!(
            !name.contains("mcp"),
            "the group of the catalogs is not a repository format: {name} is"
        );
    }
}

// ---------------------------------------------------------------------------
// The servability filter, exercised: what waits for its revision is not
// in the group, until it is
// ---------------------------------------------------------------------------

/// A copy that nobody approved is not in the group: the servability of
/// the mirror's records applies in the group as it applies in the
/// mirror's own listing. Approving makes it appear; revoking makes it
/// disappear again. The group does not serve what its catalog of origin
/// does not serve.
#[tokio::test]
async fn the_pending_copies_are_not_in_the_group_until_somebody_approves_them() {
    let (app, _dir) = the_lab_without_the_revision(&the_policy_of_an_administrator()).await;

    // Everything the mirror brought waits for a revision: the group
    // serves only the private registry.
    let (status, listing) = the_group_listing(app.clone(), "catalog=mcp-group", "alice").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        the_names(&listing),
        vec!["acme/own".to_string(), "acme/weather".to_string()],
        "the pending copies are not in the group"
    );

    // The approval of one copy makes it appear, with its origin.
    the_revision(app.clone(), MIRRORED, "2.0.0", "approve").await;
    let (status, listing) = the_group_listing(app.clone(), "catalog=mcp-group", "alice").await;
    assert_eq!(status, StatusCode::OK);
    let names = the_names(&listing);
    assert!(
        names.contains(&MIRRORED.to_string()),
        "the approved copy is in the group: {names:?}"
    );
    let servers = listing["servers"].as_array().expect("the servers");
    let mirrored = servers
        .iter()
        .find(|item| item["server"]["name"] == MIRRORED)
        .expect("the approved copy");
    assert_eq!(
        mirrored["origin"],
        json!({ "catalog": "mirrored", "upstream_id": "official" }),
        "the copy that appears says where it came from"
    );

    // The revocation makes it disappear again: a revision that does not
    // stand is not a record the group serves.
    the_revision(app.clone(), MIRRORED, "2.0.0", "revoke").await;
    let (status, listing) = the_group_listing(app, "catalog=mcp-group", "alice").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !the_names(&listing).contains(&MIRRORED.to_string()),
        "the revoked copy is not in the group"
    );
}

// ---------------------------------------------------------------------------
// The partial reader the other way round
// ---------------------------------------------------------------------------

/// A principal that reads the group and the **mirror**, and not the
/// private registry, sees only the mirror's descriptors: the private
/// member is omitted from the walk without saying whether it exists, and
/// its names never reach the listing — not even as the kept-out origin
/// of a collision, which would say the member is there. The descriptor
/// of the collision comes from the mirror, and says so.
#[tokio::test]
async fn the_names_of_the_private_registry_are_not_revealed_to_a_reader_of_the_mirror_only() {
    let (app, _dir) = the_lab(&the_policy_of_a_mirror_reader()).await;
    let (status, listing) = the_group_listing(app, "catalog=mcp-group", "bob").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "bob may read the group and the mirror"
    );
    let names = the_names(&listing);
    assert!(
        !names.contains(&PRIVATE.to_string()),
        "the private descriptor that only the private registry holds is not in the answer"
    );
    assert!(
        names.contains(&COLLISION.to_string()),
        "the collision's descriptor is served from the member bob can read"
    );
    let servers = listing["servers"].as_array().expect("the servers");
    assert!(
        servers
            .iter()
            .all(|item| item["origin"] != json!({ "catalog": "private" })),
        "nothing in the answer says it came from the member bob cannot read"
    );
    assert!(
        servers.iter().all(|item| item.get("collision").is_none()),
        "no collision names the member bob cannot read: naming it would say it is there"
    );
    let weather = servers
        .iter()
        .find(|item| item["server"]["name"] == COLLISION)
        .expect("the descriptor of the collision");
    assert_eq!(
        weather["origin"],
        json!({ "catalog": "mirrored", "upstream_id": "official" }),
        "the descriptor of the collision is the mirror's copy, and says so"
    );
}

// ---------------------------------------------------------------------------
// A member that is not there: the group is not resolved halfway
// ---------------------------------------------------------------------------

/// A group whose configuration names a member that does not exist is not
/// resolved halfway: the walk refuses it, and the reading answers with
/// the same refusal a catalog that cannot be read answers with. It is
/// the fail-closed of the group walk, and the listing does not soften it
/// into an empty page.
#[tokio::test]
async fn a_group_whose_member_does_not_exist_is_not_resolved_halfway() {
    let (app, _dir) = the_lab(&the_policy_of_an_administrator()).await;
    // The declaration succeeds: the members are checked when the group
    // is read, not when it is saved.
    the_group_named(app.clone(), "mcp-group-ghost", &["mcp-registry", "ghost"]).await;
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            "/v0.1/servers?catalog=mcp-group-ghost",
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "a group that does not resolve is not an empty listing"
    );
    let answer = the_body(response).await;
    assert_eq!(answer["title"], json!("Service Unavailable"));
    assert_eq!(
        answer["status"],
        json!(503),
        "the refusal is the problem form the contract declares"
    );
}
