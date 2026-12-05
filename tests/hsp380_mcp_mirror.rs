//! HSP-380: el espejo del registro oficial de MCP.
//!
//! Lo que se mide aquí es el **espejo**: que sincroniza los descriptores
//! del upstream **configurado** de forma paginada, idempotente y
//! reanudable, que guarda la **provenance** y exige una **revisión**, y que
//! no es ni un proxy de sesión MCP ni una descarga automática de remotos.
//!
//! El upstream del laboratorio es **un upstream de verdad**: escucha en un
//! puerto de loopback y habla HTTP con el dialecto de lectura del
//! contrato. Por eso lo que se mide aquí es el camino entero: la
//! allowlist de egress, el ámbito de los caminos, el cursor opaco, la
//! marca de agua y el estado del paquete.
//!
//! El oráculo es el del enunciado: un registro compatible con **dos
//! versiones**, con paginación y con retirada; el consumidor de la API y
//! la descarga del paquete; y la prueba negativa de una URL fuera de la
//! allowlist.

use std::sync::Arc;

use axum::http::StatusCode;
use hodei_catalog::{CatalogWriter, PackageCoordinates, Publication, RepositoryFormat};
use hodei_hub::blob::{BlobStore, FileBlobStore};
use serde_json::{Value, json};
use tower::ServiceExt;

mod support;

use support::mcp_mirror_lab::{
    ACCOUNT, MemoryCatalog, PUBLIC_BASE_URL, UpstreamRecord, cedar, request, the_app, the_app_with,
    the_app_with_plane, the_plane, the_plane_of_a_forbidden_upstream, the_plane_with, the_upstream,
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
/// **Dos versiones** de un servidor, una **retirada** y un paquete
/// **externo**.
///
/// Las dos versiones son `1.99.0` y `2.0.0`: el listado del upstream las
/// ordena **como texto** (`1.99.0` antes que `2.0.0`) y su marca de
/// última versión está en `2.0.0`, que es la mayor por precedencia. Es
/// la trampa del upstream, reproducida: el primer resultado de un servidor
/// **no** es su última versión, y el espejo no la recalcula.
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
/// keeps the cursor and the mark of agua, and the next run continues.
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
/// visited**, and la sincronización lo dice con un `502`.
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
    // approved: the upstream says `deleted` and el espejo lo retira.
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

/// The mark of última versión is the **upstream's**, and the order of the
/// listing is **textual**: the two are two things.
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

/// A copy that has caducado no se sirve: el TTL manda.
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
        "a copy that has caducado no se sirve"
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

/// A package that lives **outside** of this deployment no está vendorizado,
/// y la dirección del descriptor **no** decide a dónde se va.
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
        "una referencia externa no está vendorizada: el espejo no descarga paquetes"
    );
    assert_eq!(
        package["registry_base_url"], "https://registry.npmjs.org",
        "the reference is recorded as it is"
    );

    // The address of the descriptor is **not** a destination: the client of
    // egress of the deployment la rechaza.
    let plane = the_plane(&upstream);
    let outside = url::Url::parse("https://registry.npmjs.org/weather-mcp").expect("the url");
    assert!(
        plane.fetcher.check_destination(&outside).is_err(),
        "la dirección del descriptor no decide a dónde se va"
    );
    let inside = url::Url::parse(&format!("{}/v0.1/servers", upstream.base)).expect("the url");
    assert!(
        plane.fetcher.check_destination(&inside).is_ok(),
        "el upstream configurado sí está en la allowlist"
    );
}

/// El espejo **no** es un proxy de sesión MCP: no proxea nada, no ejecuta
/// nada y no descarga nada por su cuenta.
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
    // deployment could have executed: it is the document del fabricante.
    let servers = listing["servers"].as_array().expect("the listing");
    assert!(
        !servers[0].to_string().contains("command"),
        "the mirror does not carry instructions to run"
    );
}

/// The deployment **says** that it mirrors: the capability `mcp_mirror` de
/// `GET /api/v1/capabilities` lo dice, y un despliegue sin upstream
/// declarado dice que no espeja.
///
/// La capacidad se declara en la matriz del despliegue, y es lo que un
/// cliente lee para saber si la superficie del espejo existe antes de
/// preguntarle.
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
        "un despliegue con upstream declarado y con catalogo y almacen espeja"
    );

    // Y uno sin upstream declarado no espeja, y lo dice con el motivo.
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

/// The surface of the mirror is **not** the dialect del contrato: it is a
/// surface of Hodei, y it says where every descriptor came from.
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
        "el digest es el del documento del fabricante"
    );
}

/// El cliente no puede **escribir** contra el espejo: la superficie de
/// lectura no acepta una escritura, y la de sincronización no acepta una
/// escritura del cliente contra el upstream.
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

/// El cliente tampoco puede escribir en el repositorio del espejo por la
/// **superficie raw**: lo que hay ahí es lo que compuso la
/// sincronización, y un byte que el cliente pone ahí sería un documento
/// que se hace pasar por el del fabricante.
///
/// La prueba es con el principal que **sí** puede escribir en cualquier
/// repositorio: un `403` que dependa de que al principal le falte un
/// permiso no demuestra nada.
#[tokio::test]
async fn the_raw_surface_refuses_to_write_in_the_mirror_of_the_account() {
    let upstream = the_upstream(the_records()).await;
    let dir = tempfile::tempdir().expect("the directory of the test");
    let catalog = Arc::new(MemoryCatalog::default());
    the_catalog(&catalog, &dir).await;
    let app = the_app(&upstream, catalog.clone(), &dir);

    for (method, path) in [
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
            "{method} {path}: the mirror of the account is reserved"
        );
    }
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
