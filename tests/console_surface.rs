//! The contract of the web console that the service serves.
//!
//! The console is the interface of the service: an installation that ships
//! the API without it ships a server that nobody can look at. This file
//! asserts the properties that make the difference between a console that a
//! deployment really offers and one that only works on the machine that
//! built it.
//!
//! - G1 The document that opens the console is served at the root, and it
//!   carries the configuration of the runtime: the address of the API is
//!   written into the document, and not compiled into the build.
//! - G2 The assets of the build are served with the cache they deserve: the
//!   document is asked for again, and the digested assets are kept.
//! - G3 The fallback of the application never captures the API: a path of
//!   the API that does not exist is a 404 and never the document.
//! - G4 The routes of the application are answered by the document that
//!   opens the console.
//! - G5 The bytes of the build carry no address of an API: the address is a
//!   runtime configuration, and a build that carried one would only be
//!   valid on the machine that built it.
//! - G6 A path that walks out of the directory of the console is not
//!   answered with the file it names.
//!
//! The service is driven in process, through the very fallback that the
//! router installs: the contract of the console is the contract of the
//! code, and not the contract of a mock.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use hodei_artifacts_api::config::ConsoleConfig;
use hodei_artifacts_api::console::{ConsoleAssets, ConsoleFallback};
use tower::ServiceExt;

/// The address the deployment declares for the API.
const DECLARED_API_BASE_URL: &str = "/api/v1";

/// The document of a console, as the build of it looks.
const INDEX_DOCUMENT: &str = "<!doctype html><html><head><title>Hodei Artifacts</title></head><body><div id=\"root\"></div></body></html>";

/// The bytes of an asset of the build.
///
/// The asset names no address of any API: the address is written into the
/// document at runtime.
const ASSET_BYTES: &str = "console.asset=function(e){return e};";

/// A console on the disk, with the configuration that declares it.
fn a_console(root: &std::path::Path) -> ConsoleFallback {
    let assets = std::fs::create_dir_all(root.join("assets")).expect("the directory of the assets");
    let _ = assets;
    std::fs::write(root.join("index.html"), INDEX_DOCUMENT).expect("the document");
    std::fs::write(root.join("assets").join("app-0123456789ab.js"), ASSET_BYTES)
        .expect("the asset");

    let config = ConsoleConfig {
        root: root.to_string_lossy().to_string(),
        api_base_url: DECLARED_API_BASE_URL.to_string(),
        base_path: "/".to_string(),
    };
    let assets = ConsoleAssets::the_console(&config)
        .expect("the console is declared and it is there")
        .expect("the deployment declares a console");
    ConsoleFallback::new(assets)
}

/// One request to the console, and the answer as text.
async fn ask(fallback: &ConsoleFallback, uri: &str) -> (StatusCode, String, axum::http::HeaderMap) {
    let request = Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("the request");
    let response = fallback
        .clone()
        .oneshot(request)
        .await
        .expect("the console always answers");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("the body");
    (status, String::from_utf8_lossy(&bytes).to_string(), headers)
}

#[tokio::test]
async fn the_document_carries_the_configuration_of_the_runtime() {
    let directory = tempfile::tempdir().expect("a directory");
    let console = a_console(directory.path());

    let (status, body, headers) = ask(&console, "/").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/html; charset=utf-8")
    );
    // The document names the configuration of the runtime, and the
    // configuration names the address of the API that the deployment
    // declared.
    assert!(body.contains("__HODEI_CONSOLE_CONFIG__"), "{body}");
    assert!(body.contains(DECLARED_API_BASE_URL), "{body}");
    // The configuration is written before the head ends, so the browser
    // reads it before it runs the application.
    let configuration = body
        .find("__HODEI_CONSOLE_CONFIG__")
        .expect("the configuration");
    let head = body.find("</head>").expect("the head");
    assert!(configuration < head, "{body}");
}

#[tokio::test]
async fn the_assets_are_served_with_the_cache_they_deserve() {
    let directory = tempfile::tempdir().expect("a directory");
    let console = a_console(directory.path());

    let (status, body, headers) = ask(&console, "/assets/app-0123456789ab.js").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, ASSET_BYTES);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("public, max-age=31536000, immutable")
    );

    // The document is asked for again: it names the assets of the build
    // and the configuration of the runtime, and both change.
    let (_, _, headers) = ask(&console, "/").await;
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
}

#[tokio::test]
async fn the_fallback_of_the_application_never_captures_the_api() {
    let directory = tempfile::tempdir().expect("a directory");
    let console = a_console(directory.path());

    for path in [
        "/api",
        "/api/v1",
        "/api/v1/account/usage",
        "/api/v1/does-not-exist",
        "/health",
        "/v2/",
        "/repository/some/artifact",
        "/.well-known/packslip.json",
    ] {
        let (status, body, _) = ask(&console, path).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "the path {path} is not the console"
        );
        assert!(
            !body.contains("__HODEI_CONSOLE_CONFIG__"),
            "the path {path} was answered by the console"
        );
    }
}

#[tokio::test]
async fn the_routes_of_the_application_are_answered_by_the_document() {
    let directory = tempfile::tempdir().expect("a directory");
    let console = a_console(directory.path());

    for path in [
        "/console/repositories",
        "/login",
        "/console/packages/acme/name",
    ] {
        let (status, body, _) = ask(&console, path).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "the path {path} is a route of the console"
        );
        assert!(body.contains("__HODEI_CONSOLE_CONFIG__"), "{path}");
    }
}

#[tokio::test]
async fn the_bytes_of_the_build_carry_no_address_of_an_api() {
    let directory = tempfile::tempdir().expect("a directory");
    let console = a_console(directory.path());

    let (_, body, _) = ask(&console, "/assets/app-0123456789ab.js").await;

    assert!(
        !body.contains("localhost"),
        "the build carries the address of a machine: {body}"
    );
    assert!(
        !body.contains(DECLARED_API_BASE_URL),
        "the build carries the address of the API: {body}"
    );
}

#[tokio::test]
async fn a_path_that_walks_out_of_the_console_is_not_answered_with_the_file_it_names() {
    let directory = tempfile::tempdir().expect("a directory");
    let console = a_console(directory.path());

    let secret = directory.path().join("secret.txt");
    std::fs::write(&secret, "the secret of the machine").expect("the file");

    for path in [
        "/../secret.txt",
        "/assets/../../secret.txt",
        "/..%2Fsecret.txt",
    ] {
        let (status, body, _) = ask(&console, path).await;
        assert!(
            !body.contains("the secret of the machine"),
            "the path {path} was answered with the file it names"
        );
        assert_ne!(status, StatusCode::OK);
    }
}

#[tokio::test]
async fn a_console_that_is_declared_and_is_not_there_is_an_error() {
    let directory = tempfile::tempdir().expect("a directory");

    let config = ConsoleConfig {
        root: directory
            .path()
            .join("does-not-exist")
            .to_string_lossy()
            .to_string(),
        api_base_url: DECLARED_API_BASE_URL.to_string(),
        base_path: "/".to_string(),
    };
    assert!(
        ConsoleAssets::the_console(&config).is_err(),
        "a console that is declared and is not there is an error"
    );

    let config = ConsoleConfig {
        root: directory.path().to_string_lossy().to_string(),
        api_base_url: DECLARED_API_BASE_URL.to_string(),
        base_path: "/".to_string(),
    };
    assert!(
        ConsoleAssets::the_console(&config).is_err(),
        "a directory that holds no document is not a console"
    );
}
