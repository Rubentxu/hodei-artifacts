//! The web console of the service.
//!
//! The console is a single-page application: a build of static files that
//! the browser loads once and that then talks to the API of the same
//! origin. Two properties are decided here, and both of them are the
//! difference between a console that a deployment really offers and one
//! that only works on the machine that built it:
//!
//! 1. **The address of the API is decided at runtime.** The build carries
//!    no address of any API: the service writes the configuration it was
//!    given into the document it serves, and the browser reads it from
//!    there. One build is therefore valid for every deployment that serves
//!    it, and a deployment that moves the API does not have to rebuild
//!    the console.
//! 2. **The fallback of the application never captures the API.** A path
//!    that belongs to the API and does not exist is a 404 of the API, and
//!    never the document of the console. A client that asks for a path of
//!    the API and receives HTML would read a document as an answer.
//!
//! Nothing that is written into the document is a secret: the browser
//! reads the address of the API it has to reach and the version of the
//! service that answers. A credential never travels this way.

use crate::config::ConsoleConfig;
use axum::{
    body::Body,
    extract::Request,
    http::{HeaderValue, Method, StatusCode, header},
    response::Response,
};
use std::path::{Path, PathBuf};

/// The document that opens the console.
const INDEX_FILE: &str = "index.html";

/// The name of the global the browser reads the configuration from.
pub const RUNTIME_CONFIG_GLOBAL: &str = "__HODEI_CONSOLE_CONFIG__";

/// The prefixes of the paths that the service owns.
///
/// These are the surfaces of the protocol: the versioned API, the raw
/// content, the mirrors, the distribution, the registry and the probes.
/// A path under one of them is answered by the surface that owns it, and
/// the console never answers in its place.
const RESERVED_PREFIXES: &[&str] = &[
    "/api",
    "/api-docs",
    "/swagger-ui",
    "/health",
    "/repository",
    "/npm",
    "/pypi",
    "/cargo",
    "/apt",
    "/yum",
    "/terraform",
    "/conan",
    "/galaxy",
    "/go",
    "/hf",
    "/apm",
    "/nuget",
    "/helm",
    "/v2",
    "/v0.1",
    "/mcp",
    "/token",
    "/.well-known",
];

/// The cache of the document that opens the console.
///
/// The document names the assets of the build and the configuration of the
/// runtime, so it has to be asked for again: a browser that keeps it
/// would keep a configuration that is no longer the one of the service.
const INDEX_CACHE_CONTROL: &str = "no-cache";

/// The cache of the assets whose name carries the digest of their content.
///
/// The name of the asset changes when its content changes, so the browser
/// may keep it for as long as it likes.
const ASSET_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

/// The cache of the files that are neither the document nor a digested
/// asset.
const DEFAULT_CACHE_CONTROL: &str = "public, max-age=3600";

/// Why the console cannot be served.
#[derive(Debug)]
pub enum ConsoleError {
    /// The declared directory does not exist.
    MissingRoot(PathBuf),
    /// The declared directory holds no document to serve.
    MissingIndex(PathBuf),
    /// The prefix cannot safely identify a path inside this origin.
    InvalidBasePath(String),
}

impl std::fmt::Display for ConsoleError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConsoleError::InvalidBasePath(path) => {
                write!(
                    formatter,
                    "the console prefix {path:?} must identify a path inside this origin"
                )
            }
            ConsoleError::MissingRoot(root) => {
                write!(formatter, "the console directory {root:?} does not exist")
            }
            ConsoleError::MissingIndex(root) => write!(
                formatter,
                "the console directory {root:?} holds no {INDEX_FILE}, so there is no console to serve"
            ),
        }
    }
}

impl std::error::Error for ConsoleError {}

/// The console of a deployment: the directory of the build and the
/// configuration that the browser reads.
#[derive(Debug, Clone)]
pub struct ConsoleAssets {
    /// The directory that holds the build.
    root: PathBuf,
    /// The same directory, resolved: a file that lives outside of it is
    /// not part of the console.
    resolved_root: PathBuf,
    /// The address of the API that the browser calls.
    api_base_url: String,
    /// The prefix the console is served under.
    base_path: String,
    /// The version of the service that serves the console.
    version: String,
}

impl ConsoleAssets {
    /// The console of a deployment, when it declares one.
    ///
    /// A deployment that declares no console has none: `Ok(None)`. A
    /// deployment that declares one and does not have it is an error, and
    /// the error says which directory is wrong.
    pub fn the_console(config: &ConsoleConfig) -> Result<Option<Self>, ConsoleError> {
        let root = config.root.trim();
        if root.is_empty() {
            return Ok(None);
        }

        let base_path = normalize_base_path(&config.base_path);
        if !base_path.starts_with('/')
            || base_path.starts_with("//")
            || base_path.contains('\\')
            || base_path.chars().any(char::is_control)
            || base_path
                .split('/')
                .any(|segment| matches!(segment, "." | ".."))
        {
            return Err(ConsoleError::InvalidBasePath(base_path));
        }
        let root = PathBuf::from(root);
        if !root.is_dir() {
            return Err(ConsoleError::MissingRoot(root));
        }
        if !root.join(INDEX_FILE).is_file() {
            return Err(ConsoleError::MissingIndex(root));
        }
        let resolved_root = root.canonicalize().unwrap_or_else(|_| root.clone());

        Ok(Some(Self {
            root,
            resolved_root,
            api_base_url: config.api_base_url.trim().to_string(),
            base_path,
            version: env!("CARGO_PKG_VERSION").to_string(),
        }))
    }

    /// The address of the API that the browser calls.
    pub fn api_base_url(&self) -> &str {
        &self.api_base_url
    }

    /// The prefix the console is served under.
    pub fn base_path(&self) -> &str {
        &self.base_path
    }

    /// The version of the service that serves the console.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// The path of the console inside the origin, without the prefix it
    /// is served under.
    ///
    /// `None` when the path belongs to another surface: the console is
    /// not served under a prefix that the request does not carry.
    fn relative_path(&self, path: &str) -> Option<String> {
        if self.base_path == "/" {
            return Some(path.to_string());
        }
        if path == self.base_path {
            return Some("/".to_string());
        }
        path.strip_prefix(&self.base_path)
            .filter(|rest| rest.starts_with('/'))
            .map(|rest| rest.to_string())
    }

    /// Whether the path names something the console can answer.
    ///
    /// A path that walks up leaves the directory of the console, and a
    /// segment with a separator in it is a name the protocol of the path
    /// does not allow. Neither is a route of the application: they are
    /// refused, not answered with the document that opens the console.
    fn is_answerable(&self, relative: &str) -> bool {
        relative.split('/').all(|segment| {
            segment.is_empty()
                || segment == "."
                || (segment != ".." && !segment.contains('\\') && !segment.contains('\0'))
        })
    }

    /// The file of the build that answers a path of the console.
    ///
    /// `None` when there is no such file: the answer is then the document
    /// that opens the console, which is what the routes of the
    /// application need.
    fn file_of(&self, relative: &str) -> Option<PathBuf> {
        if !self.is_answerable(relative) {
            return None;
        }
        let mut candidate = self.root.clone();
        for segment in relative.split('/') {
            if segment.is_empty() || segment == "." {
                continue;
            }
            candidate.push(segment);
        }
        if candidate == self.root {
            return None;
        }
        if !candidate.is_file() {
            return None;
        }
        // A symbolic link may point outside of the directory of the
        // console, and the build has no reason to hold one.
        let resolved = candidate.canonicalize().ok()?;
        if !resolved.starts_with(&self.resolved_root) {
            return None;
        }
        Some(candidate)
    }

    /// The configuration that the browser reads, as the text of a script.
    ///
    /// The values are public by definition: the address of the API the
    /// browser has to reach and the version of the service that answers.
    fn runtime_config_script(&self) -> String {
        let configuration = serde_json::json!({
            "apiBaseUrl": self.api_base_url,
            "basePath": self.base_path,
            "version": self.version,
        });
        format!(
            "<script>window.{RUNTIME_CONFIG_GLOBAL}=Object.freeze({});</script>",
            escape_for_script(&configuration.to_string())
        )
    }

    /// The document that opens the console, with the configuration of the
    /// runtime written into it.
    fn document_with_runtime_config(&self, document: &str) -> String {
        // A trailing slash and an origin-absolute base keep relative build URLs
        // stable on both a slashless entry and arbitrarily nested application routes.
        let mut href = String::new();
        for byte in self.base_path.bytes() {
            if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
                href.push(byte as char);
            } else {
                use std::fmt::Write;
                let _ = write!(href, "%{byte:02X}");
            }
        }
        if !href.ends_with('/') {
            href.push('/');
        }
        let script = format!("<base href=\"{href}\">{}", self.runtime_config_script());
        match position_of_head_start(document) {
            Some(position) => {
                let mut result = String::with_capacity(document.len() + script.len());
                result.push_str(&document[..position]);
                result.push_str(&script);
                result.push_str(&document[position..]);
                result
            }
            None => format!("{script}{document}"),
        }
    }
}

/// The fallback of the service when the deployment serves a console.
///
/// It answers the paths that belong to no surface of the service: the
/// files of the build, and the document that opens the console for the
/// routes of the application.
#[derive(Debug, Clone)]
pub struct ConsoleFallback {
    assets: ConsoleAssets,
}

impl ConsoleFallback {
    /// The fallback of a console.
    pub fn new(assets: ConsoleAssets) -> Self {
        Self { assets }
    }
}

impl tower::Service<Request> for ConsoleFallback {
    type Response = Response;
    type Error = std::convert::Infallible;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Response, Self::Error>> + Send + 'static>,
    >;

    fn poll_ready(
        &mut self,
        _context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request) -> Self::Future {
        let assets = self.assets.clone();
        Box::pin(async move { Ok(serve(assets, request).await) })
    }
}

/// Answers a request that belongs to no surface of the service.
async fn serve(assets: ConsoleAssets, request: Request) -> Response {
    let method = request.method().clone();
    let raw_path = request.uri().path().to_string();

    if method != Method::GET && method != Method::HEAD {
        return method_not_allowed();
    }

    // The path is read decoded: what the request names is what the
    // decision reads, and a name that walks up is a name that leaves the
    // directory of the console.
    let Some(path) = the_decoded_path(&raw_path) else {
        return not_found();
    };

    // The paths of the service are answered by the surface that owns
    // them, and the console never answers in their place.
    if is_reserved_path(&path) {
        return not_found();
    }

    let Some(relative) = assets.relative_path(&path) else {
        return not_found();
    };

    // A path that walks out of the directory of the console is not a
    // route of the application: it is refused, and the document that
    // opens the console does not answer in its place.
    if !assets.is_answerable(&relative) {
        return not_found();
    }

    match assets
        .file_of(&relative)
        .filter(|file| file != &assets.root.join(INDEX_FILE))
    {
        Some(file) => match tokio::fs::read(&file).await {
            Ok(bytes) => {
                let content_type = content_type_of(&file);
                let cache_control = cache_control_of(&relative);
                respond(
                    StatusCode::OK,
                    content_type,
                    cache_control,
                    bytes,
                    method == Method::HEAD,
                )
            }
            Err(_) => not_found(),
        },
        None => {
            let index = assets.root.join(INDEX_FILE);
            let Ok(bytes) = tokio::fs::read(&index).await else {
                return not_found();
            };
            let document = String::from_utf8_lossy(&bytes).to_string();
            let document = assets.document_with_runtime_config(&document);
            respond(
                StatusCode::OK,
                "text/html; charset=utf-8",
                INDEX_CACHE_CONTROL,
                document.into_bytes(),
                method == Method::HEAD,
            )
        }
    }
}

/// Whether a path belongs to a surface of the service.
///
/// The comparison is made on the boundaries of the segments, so that a
/// path that only starts like one of them (`/apiary`) is not a path of
/// the API.
pub fn is_reserved_path(path: &str) -> bool {
    RESERVED_PREFIXES.iter().any(|prefix| {
        path == *prefix
            || path
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// The position immediately after the opening head tag.
///
/// The base and runtime configuration must precede every build asset URL.
fn position_of_head_start(document: &str) -> Option<usize> {
    let lowercase = document.to_ascii_lowercase();
    let start = lowercase.find("<head")?;
    let rest = &lowercase[start + "<head".len()..];
    if !rest.starts_with('>') && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    rest.find('>').map(|end| start + "<head".len() + end + 1)
}

/// The path of a request, decoded.
///
/// The path arrives **encoded**: a `%2e%2e` is the name of a segment that
/// walks up, and a `%2f` is a separator that the segment it hides does not
/// declare. The path is decoded before anything is looked up, so what the
/// decision reads is the path the request names and not the text it
/// carries.
///
/// A path that cannot be decoded has no answer: `None` is the refusal.
fn the_decoded_path(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = the_hex_digit(*bytes.get(index + 1)?)?;
                let low = the_hex_digit(*bytes.get(index + 2)?)?;
                out.push((high << 4) | low);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// The value of a hexadecimal digit.
fn the_hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// The content type of a file of the build.
fn content_type_of(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") | Some("map") | Some("webmanifest") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/vnd.microsoft.icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// The cache of a file of the build.
fn cache_control_of(relative: &str) -> &'static str {
    if relative == "/" || relative.trim_start_matches('/') == INDEX_FILE {
        return INDEX_CACHE_CONTROL;
    }
    if relative.starts_with("/assets/") {
        return ASSET_CACHE_CONTROL;
    }
    DEFAULT_CACHE_CONTROL
}

/// A response with a body, a content type and a cache.
fn respond(
    status: StatusCode,
    content_type: &'static str,
    cache_control: &'static str,
    body: Vec<u8>,
    head_only: bool,
) -> Response {
    let mut response = Response::new(if head_only {
        Body::empty()
    } else {
        Body::from(body)
    });
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// The answer of a path that is not there.
///
/// The body is empty, like the answer of the router for a path it does
/// not know: the console does not change what a client of the API sees.
fn not_found() -> Response {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(Body::empty())
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

/// The answer of a method the console does not serve.
fn method_not_allowed() -> Response {
    Response::builder()
        .status(StatusCode::METHOD_NOT_ALLOWED)
        .header(header::ALLOW, HeaderValue::from_static("GET, HEAD"))
        .body(Body::empty())
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

/// The prefix the console is served under, in its canonical form.
fn normalize_base_path(base_path: &str) -> String {
    let trimmed = base_path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return "/".to_string();
    }
    trimmed.trim_end_matches('/').to_string()
}

/// Escapes the characters that would end the script that carries the
/// configuration.
///
/// The configuration is written into a script of the document, so a
/// value that holds `<` would open a tag, and a value that holds the
/// end of the script would close it.
fn escape_for_script(json: &str) -> String {
    let mut escaped = String::with_capacity(json.len());
    for character in json.chars() {
        match character {
            '<' => escaped.push_str("\\u003c"),
            '>' => escaped.push_str("\\u003e"),
            '&' => escaped.push_str("\\u0026"),
            '\u{2028}' => escaped.push_str("\\u2028"),
            '\u{2029}' => escaped.push_str("\\u2029"),
            other => escaped.push(other),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_paths_of_the_api_are_not_the_console() {
        assert!(is_reserved_path("/api"));
        assert!(is_reserved_path("/api/v1"));
        assert!(is_reserved_path("/api/v1/account/usage"));
        assert!(is_reserved_path("/health/ready"));
        assert!(is_reserved_path("/v2/"));
        assert!(is_reserved_path("/.well-known/packslip.json"));
    }

    #[test]
    fn a_path_that_only_starts_like_a_surface_is_the_console() {
        assert!(!is_reserved_path("/apiary"));
        assert!(!is_reserved_path("/"));
        assert!(!is_reserved_path("/console"));
        assert!(!is_reserved_path("/repositories"));
    }

    #[test]
    fn the_prefix_of_the_console_is_canonical() {
        assert_eq!(normalize_base_path(""), "/");
        assert_eq!(normalize_base_path("/"), "/");
        assert_eq!(normalize_base_path("/console"), "/console");
        assert_eq!(normalize_base_path("/console/"), "/console");
    }

    #[test]
    fn the_configuration_of_the_runtime_carries_no_secret_and_no_localhost() {
        let assets = ConsoleAssets {
            root: PathBuf::from("/tmp"),
            resolved_root: PathBuf::from("/tmp"),
            api_base_url: "/api/v1".to_string(),
            base_path: "/".to_string(),
            version: "1.2.3".to_string(),
        };
        let script = assets.runtime_config_script();
        assert!(script.contains("\"apiBaseUrl\":\"/api/v1\""));
        assert!(script.contains(RUNTIME_CONFIG_GLOBAL));
        assert!(!script.contains("localhost"));
    }

    #[test]
    fn the_document_carries_the_configuration_of_the_runtime() {
        let assets = ConsoleAssets {
            root: PathBuf::from("/tmp"),
            resolved_root: PathBuf::from("/tmp"),
            api_base_url: "/api/v1".to_string(),
            base_path: "/".to_string(),
            version: "1.2.3".to_string(),
        };
        let document = assets.document_with_runtime_config(
            "<html><head><title>x</title></head><body></body></html>",
        );
        assert!(document.contains(RUNTIME_CONFIG_GLOBAL));
        assert!(document.find("</head>").is_some());
        // The script is written before the head ends, so the browser reads
        // the configuration before it runs the application.
        let script = document
            .find(RUNTIME_CONFIG_GLOBAL)
            .expect("the script is there");
        let head_end = document.find("</head>").expect("the head ends");
        assert!(script < head_end);
    }

    #[test]
    fn a_value_that_would_close_the_script_is_escaped() {
        let escaped = escape_for_script("\"a</script><b>\"");
        assert!(!escaped.contains("</script>"));
        assert!(escaped.contains("\\u003c"));
    }
}
