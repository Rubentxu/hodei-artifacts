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
    std::fs::create_dir_all(root.join("assets")).expect("the directory of the assets");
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
async fn a_missing_asset_is_not_answered_with_the_document() {
    let directory = tempfile::tempdir().expect("a directory");
    let console = a_console(directory.path());

    // HSP-493.6: a build whose assets are not under the served root must
    // not produce a blank page that only the network tab can explain. A
    // missing asset is a 404, never the document dressed as JavaScript.
    for path in [
        "/assets/index-abc123.js",
        "/assets/index-abc123.css",
        "/assets/vendor-abc123.png",
        "/assets/no-such-file",
        "/vite.svg",
        "/favicon.ico",
        "/assets/main.JS",
    ] {
        let (status, body, headers) = ask(&console, path).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "the missing asset {path} is not the document"
        );
        assert!(
            !body.contains("__HODEI_CONSOLE_CONFIG__"),
            "the missing asset {path} was answered with the document"
        );
        assert_ne!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8"),
            "the missing asset {path} carries the type of the document"
        );
    }
}

#[tokio::test]
async fn an_existing_css_asset_is_served_with_its_own_type() {
    let directory = tempfile::tempdir().expect("a directory");
    let console = a_console(directory.path());
    std::fs::write(
        directory.path().join("assets").join("app-0123456789ab.css"),
        "body{margin:0}",
    )
    .expect("the css asset");

    let (status, body, headers) = ask(&console, "/assets/app-0123456789ab.css").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "body{margin:0}");
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/css; charset=utf-8")
    );
}

#[tokio::test]
async fn an_application_route_with_dots_that_are_not_an_asset_extension_is_the_document() {
    let directory = tempfile::tempdir().expect("a directory");
    let console = a_console(directory.path());

    let (status, body, _) = ask(
        &console,
        "/console/packages/libs/requests/2.32.3/requests-2.32.3.tar.gz",
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("__HODEI_CONSOLE_CONFIG__"), "{body}");
}

#[tokio::test]
async fn a_package_route_that_names_an_asset_like_file_is_the_document() {
    let directory = tempfile::tempdir().expect("a directory");
    let console = a_console(directory.path());

    // HSP-493.6 (goldfish A1): the wildcard route
    // /console/packages/:repository/* generates links whose rest names
    // repository content (dist/app.js, style.css, img/logo.png). On
    // reload or share, that link reaches the fallback with an asset
    // extension and is still a route of the application: no such file
    // exists under the console root, so the document answers it.
    for path in [
        "/console/packages/acme/dist/app.js",
        "/console/packages/acme/style.css",
        "/console/packages/acme/img/logo.png",
    ] {
        let (status, body, headers) = ask(&console, path).await;
        assert_eq!(status, StatusCode::OK, "the package route {path}");
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8"),
            "the package route {path}"
        );
        assert!(body.contains("__HODEI_CONSOLE_CONFIG__"), "{path}: {body}");
    }

    // The exemption does not widen to the assets directory or to the
    // rest of the roots: a missing build asset still is a 404.
    for path in ["/assets/index.js", "/vite.svg"] {
        let (status, body, _) = ask(&console, path).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "the missing asset {path} is not the document"
        );
        assert!(
            !body.contains("__HODEI_CONSOLE_CONFIG__"),
            "the missing asset {path} was answered with the document"
        );
    }
}

#[tokio::test]
async fn the_served_document_shows_a_visible_notice_if_the_application_never_mounts() {
    let directory = tempfile::tempdir().expect("a directory");
    let console = a_console(directory.path());

    let (status, body, _) = ask(&console, "/").await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("id=\"hodei-boot-fallback\""),
        "the document carries no visible boot notice: {body}"
    );
    assert!(body.contains("La consola no se pudo cargar"), "{body}");
    assert!(body.contains("Reintentar"), "{body}");
    assert!(body.contains("<noscript"), "{body}");
    assert!(body.contains("childElementCount"), "{body}");
    // Shown at 8 s is not shown forever (goldfish A2): after showing
    // it, the script watches #root and hides the notice again as soon
    // as the late application populates it.
    assert!(body.contains("MutationObserver"), "{body}");
    assert!(body.contains("setInterval"), "{body}");
    assert!(body.contains("hidden=true"), "{body}");
}

#[tokio::test]
async fn a_document_that_already_carries_the_boot_notice_is_not_given_a_second_one() {
    let directory = tempfile::tempdir().expect("a directory");
    let _ = a_console(directory.path());
    std::fs::write(
        directory.path().join("index.html"),
        "<!doctype html><html><head><title>x</title></head><body><div id=\"root\"></div><div id=\"hodei-boot-fallback\">ya-presente</div></body></html>",
    )
    .expect("the document");
    let assets = ConsoleAssets::the_console(&ConsoleConfig {
        root: directory.path().to_string_lossy().to_string(),
        api_base_url: DECLARED_API_BASE_URL.to_string(),
        base_path: "/".to_string(),
    })
    .expect("the console")
    .expect("the declaration");
    let console = ConsoleFallback::new(assets);

    let (_, body, _) = ask(&console, "/").await;

    assert_eq!(
        body.matches("id=\"hodei-boot-fallback\"").count(),
        1,
        "{body}"
    );
    assert!(body.contains("ya-presente"), "{body}");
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

#[tokio::test]
async fn published_documents_share_runtime_base_and_cache_before_asset_resolution() {
    let directory = tempfile::tempdir().expect("a directory");
    let _ = a_console(directory.path());
    std::fs::write(directory.path().join("index.html"),
        "<!doctype html><html><head><script type=\"module\" src=\"./assets/app-0123456789ab.js\"></script></head><body></body></html>").unwrap();
    for prefix in ["/", "/portal/tools"] {
        let assets = ConsoleAssets::the_console(&ConsoleConfig {
            root: directory.path().to_string_lossy().into_owned(),
            base_path: prefix.into(),
            api_base_url: DECLARED_API_BASE_URL.into(),
        })
        .unwrap()
        .unwrap();
        let console = ConsoleFallback::new(assets);
        let base = if prefix == "/" {
            "/".to_string()
        } else {
            format!("{prefix}/")
        };
        let mut documents = Vec::new();
        for path in [
            prefix.to_string(),
            base.clone(),
            format!("{base}index.html"),
            format!("{base}console/packages/repo/name?tab=trust"),
        ] {
            let (status, body, headers) = ask(&console, &path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(headers[header::CACHE_CONTROL], "no-cache", "{path}");
            assert!(body.contains("__HODEI_CONSOLE_CONFIG__"), "{path}: {body}");
            let base_tag = format!("<base href=\"{base}\">");
            assert!(
                body.find(&base_tag).unwrap() < body.find("src=").unwrap(),
                "{body}"
            );
            assert!(body.contains("\"apiBaseUrl\":\"/api/v1\""));
            documents.push(body);
            let response = console
                .clone()
                .oneshot(
                    Request::builder()
                        .method("HEAD")
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-cache");
            assert!(
                axum::body::to_bytes(response.into_body(), 1024)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        assert!(documents.windows(2).all(|pair| pair[0] == pair[1]));
        let (status, body, _) = ask(&console, &format!("{base}assets/app-0123456789ab.js")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, ASSET_BYTES);
        for path in [
            format!("{base}%2e%2e/secret"),
            "/api/v1/unknown".into(),
            "/health".into(),
        ] {
            assert_eq!(ask(&console, &path).await.0, StatusCode::NOT_FOUND);
        }
        if prefix != "/" {
            assert_eq!(
                ask(&console, "/assets/app-0123456789ab.js").await.0,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                ask(&console, "/portal/toolsmith").await.0,
                StatusCode::NOT_FOUND
            );
        }
    }
}

#[tokio::test]
async fn an_empty_root_disables_documents_and_assets_without_disabling_the_api() {
    let config = ConsoleConfig {
        root: String::new(),
        api_base_url: DECLARED_API_BASE_URL.into(),
        base_path: "/".into(),
    };
    assert!(ConsoleAssets::the_console(&config).unwrap().is_none());
    let mut router =
        axum::Router::new().route("/api/v1/example", axum::routing::get(|| async { "api" }));
    if let Some(assets) = ConsoleAssets::the_console(&config).unwrap() {
        router = router.fallback_service(ConsoleFallback::new(assets));
    }
    for path in ["/", "/index.html", "/assets/app.js"] {
        let response = router
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    let response = router
        .oneshot(
            Request::builder()
                .uri("/api/v1/example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap(),
        "api"
    );
}

#[tokio::test]
#[ignore = "requires the real frontend build supplied by the distribution contract"]
async fn real_build_urls_resolve_from_entry_and_deep_links() {
    let root = std::path::PathBuf::from(
        std::env::var_os("HODEI_CONSOLE_BUILD_ROOT").expect("the real build root"),
    );
    let image_root = include_str!("../Containerfile")
        .lines()
        .find_map(|line| line.strip_prefix("ENV HODEI_CONSOLE__ROOT="))
        .expect("the official image console root");
    for enabled in [true, false] {
        let output = std::process::Command::new("helm")
            .args([
                "template",
                "console-contract",
                "charts/hodei-artifacts",
                "--set",
                "graph.credentials.existingSecret=contract-credentials",
                "--set",
                "graph.tls.caConfigMap=contract-ca",
                "--set",
                "graph.endpoint=alpha.example.invalid:9080",
                "--set",
                &format!("console.enabled={enabled}"),
            ])
            .output()
            .expect("Helm is required by the distribution contract");
        assert!(
            output.status.success(),
            "Helm render failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let rendered = String::from_utf8(output.stdout).unwrap();
        let chart_root = rendered
            .lines()
            .skip_while(|line| !line.contains("name: HODEI_CONSOLE__ROOT"))
            .nth(1)
            .expect("chart must override the image console root")
            .trim()
            .strip_prefix("value: ")
            .unwrap()
            .split('"')
            .nth(1)
            .unwrap()
            .to_string();
        let mut environment = std::collections::HashMap::from([(
            "HODEI_CONSOLE__ROOT".to_string(),
            image_root.to_string(),
        )]);
        environment.insert("HODEI_CONSOLE__ROOT".into(), chart_root);
        #[derive(serde::Deserialize)]
        struct Deployment {
            console: ConsoleConfig,
        }
        let effective = config::Config::builder()
            .add_source(
                config::Environment::with_prefix("HODEI")
                    .prefix_separator("_")
                    .separator("__")
                    .try_parsing(true)
                    .source(Some(environment)),
            )
            .build()
            .unwrap()
            .try_deserialize::<Deployment>()
            .unwrap()
            .console;
        if enabled {
            assert_eq!(effective.root, image_root);
        } else {
            assert!(effective.root.is_empty());
            assert!(ConsoleAssets::the_console(&effective).unwrap().is_none());
        }
    }
    fn quoted_values(text: &str) -> Vec<&str> {
        let mut values = Vec::new();
        let mut remaining = text;
        while let Some(start) = remaining.find(['\'', '"']) {
            let quote = remaining.as_bytes()[start] as char;
            remaining = &remaining[start + 1..];
            let Some(end) = remaining.find(quote) else {
                break;
            };
            values.push(&remaining[..end]);
            remaining = &remaining[end + 1..];
        }
        values
    }
    fn attribute_values<'a>(document: &'a str, attribute: &str) -> Vec<&'a str> {
        document
            .split(&format!("{attribute}=\""))
            .skip(1)
            .filter_map(|rest| rest.split_once('"').map(|(value, _)| value))
            .collect()
    }
    for prefix in ["/", "/portal/tools"] {
        let assets = ConsoleAssets::the_console(&ConsoleConfig {
            root: root.to_string_lossy().into_owned(),
            base_path: prefix.into(),
            api_base_url: DECLARED_API_BASE_URL.into(),
        })
        .unwrap()
        .unwrap();
        let console = ConsoleFallback::new(assets);
        let expected_base = if prefix == "/" {
            "/".into()
        } else {
            format!("{prefix}/")
        };
        for entry in [
            prefix.to_string(),
            format!("{expected_base}index.html"),
            format!("{expected_base}console/packages/repo/folder/file?tab=trust"),
        ] {
            let (status, document, _) = ask(&console, &entry).await;
            assert_eq!(status, StatusCode::OK);
            let page_url = url::Url::parse(&format!("https://console.example{entry}")).unwrap();
            let base = attribute_values(&document, "href")
                .into_iter()
                .next()
                .expect("runtime document base");
            assert!(document.contains(&format!("<base href=\"{base}\">")));
            let document_base = page_url.join(base).unwrap();
            assert_eq!(document_base.path(), expected_base);
            let mut pending = attribute_values(&document, "src")
                .into_iter()
                .chain(attribute_values(&document, "href"))
                .filter(|href| *href != base)
                .map(|href| document_base.join(href).unwrap())
                .collect::<Vec<_>>();
            let mut visited = std::collections::BTreeSet::new();
            let mut scripts = 0;
            let mut styles = 0;
            let mut icons = 0;
            while let Some(asset_url) = pending.pop() {
                assert_eq!(asset_url.origin(), page_url.origin());
                assert!(
                    asset_url.path().starts_with(&expected_base),
                    "asset escaped the prefix: {asset_url}"
                );
                if !visited.insert(asset_url.to_string()) {
                    continue;
                }
                let response = console
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri(asset_url.path())
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK, "{asset_url}");
                let headers = response.headers().clone();
                let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
                    .await
                    .unwrap();
                let relative = asset_url.path().strip_prefix(&expected_base).unwrap();
                let disk = std::fs::read(root.join(relative))
                    .unwrap_or_else(|error| panic!("{asset_url}: {error}"));
                assert_eq!(
                    bytes.as_ref(),
                    disk,
                    "fallback HTML must not mask a missing asset: {asset_url}"
                );
                let content = String::from_utf8_lossy(&bytes);
                let extension = std::path::Path::new(relative)
                    .extension()
                    .unwrap()
                    .to_str()
                    .unwrap();
                let references = match extension {
                    "js" => {
                        scripts += 1;
                        assert_eq!(
                            headers[header::CONTENT_TYPE],
                            "text/javascript; charset=utf-8"
                        );
                        quoted_values(&content)
                            .into_iter()
                            .filter(|value| {
                                !value.contains([':', '\\', ' ', '\n'])
                                    // Relative imports and digested preload-map entries are
                                    // dependencies; library messages such as "index.js" are not.
                                    && (value.starts_with("./") || value.starts_with("../") || value.contains('-'))
                                    && [".js", ".css", ".svg", ".png", ".woff", ".woff2"]
                                        .iter()
                                        .any(|extension| value.ends_with(extension))
                            })
                            .collect::<Vec<_>>()
                    }
                    "css" => {
                        styles += 1;
                        assert_eq!(headers[header::CONTENT_TYPE], "text/css; charset=utf-8");
                        content
                            .split("url(")
                            .skip(1)
                            .filter_map(|rest| {
                                rest.split_once(')')
                                    .map(|(value, _)| value.trim_matches(['\'', '"', ' ']))
                            })
                            .collect()
                    }
                    "svg" | "ico" => {
                        icons += 1;
                        Vec::new()
                    }
                    _ => Vec::new(),
                };
                for reference in references {
                    if !reference.starts_with("data:") {
                        pending.push(asset_url.join(reference).unwrap());
                    }
                }
            }
            assert!(
                scripts >= 2,
                "entry plus imported build chunks were not consumed"
            );
            assert!(styles > 0, "the real stylesheet was not consumed");
            assert!(icons > 0, "the real favicon was not consumed");
        }
    }
}

#[tokio::test]
async fn document_base_cannot_inject_markup_or_leave_the_origin() {
    let directory = tempfile::tempdir().unwrap();
    let _ = a_console(directory.path());
    for prefix in [
        "//outside.example",
        "/../outside",
        "/prefix/./outside",
        "/prefix\\outside",
        "/prefix\nsegment",
    ] {
        let config = ConsoleConfig {
            root: directory.path().to_string_lossy().into_owned(),
            base_path: prefix.into(),
            api_base_url: DECLARED_API_BASE_URL.into(),
        };
        assert!(
            ConsoleAssets::the_console(&config).is_err(),
            "unsafe prefix: {prefix:?}"
        );
    }
    let prefix = "/portal\"><script>alert(1)</script>";
    let config = ConsoleConfig {
        root: directory.path().to_string_lossy().into_owned(),
        base_path: prefix.into(),
        api_base_url: "</script><script>alert(2)</script>".into(),
    };
    let console = ConsoleFallback::new(ConsoleAssets::the_console(&config).unwrap().unwrap());
    let (_, document, _) = ask(&console, "/portal%22%3E%3Cscript%3Ealert(1)%3C/script%3E").await;
    assert!(
        document.contains("<base href=\"/portal%22%3E%3Cscript%3Ealert%281%29%3C/script%3E/\">"),
        "{document}"
    );
    assert!(!document.contains("<script>alert("), "{document}");
    assert!(document.contains("\\u003c/script\\u003e"), "{document}");
}
