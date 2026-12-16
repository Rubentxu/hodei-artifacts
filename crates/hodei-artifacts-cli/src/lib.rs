//! Reusable SDK core of the `hodei-artifacts-cli` terminal client.
//!
//! The client is a thin passthrough over the application profile the
//! server already serves: it adds no DTO of its own, wraps no answer in
//! an envelope of its own and invents no parameter the served contract
//! does not declare. A successful call returns the response body exactly
//! as the server sent it; a failed call returns a typed error that keeps
//! the HTTP status, the `error` and `message` of the served error body
//! and the correlation of the invocation.
//!
//! Authentication is a Bearer token supplied by the caller. The token is
//! never read from the environment here and never accepted as a command
//! argument by the binary: a token in `argv` would be visible in the
//! process list. A client without a token cannot be built, so no request
//! is ever sent unauthenticated by accident.
//!
//! Every client carries its own `x-request-id`, generated when the client
//! is built. The server accepts the caller-supplied value as the
//! correlation of the invocation (see `correlation_id` in the API
//! handlers), so the identifier a client sends is the identifier its
//! errors keep.

use std::fmt;

/// The base URL used when neither the flag nor the environment names one.
pub const DEFAULT_BASE_URL: &str = "http://localhost:8080";

/// Why a call could not be completed.
///
/// The variants are kept apart because they are answered differently: a
/// missing token or a bad invocation is the caller's problem to fix
/// before anything is sent, a transport failure means the server was
/// never reached, and an HTTP answer is the server's own verdict, kept
/// with its status and its correlation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// No credential was supplied, so no request was sent.
    MissingToken,
    /// The invocation itself is not coherent: an empty name, a body that
    /// is not JSON. Nothing was sent.
    Usage(String),
    /// The request never produced an HTTP answer.
    Transport(String),
    /// The server answered with an error status. `error` and `message`
    /// come from the served error body (`{"error": ..., "message": ...}`),
    /// and `correlation_id` is the correlation of this invocation: the
    /// `correlation_id` of the body when the body carries a non-blank
    /// one, else the `x-request-id` response header when the server
    /// echoes a non-blank one, else the identifier this client sent.
    /// An empty or blank value counts as absent at every step.
    Http {
        status: u16,
        error: String,
        message: String,
        correlation_id: Option<String>,
    },
}

impl ClientError {
    /// The HTTP status when the server answered, `None` otherwise.
    pub fn status(&self) -> Option<u16> {
        match self {
            ClientError::Http { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// The correlation of the invocation, when one is known.
    pub fn correlation_id(&self) -> Option<&str> {
        match self {
            ClientError::Http { correlation_id, .. } => correlation_id.as_deref(),
            _ => None,
        }
    }

    /// The machine-readable kind of the failure: the served `error` for
    /// an HTTP answer, a fixed kind for a local failure.
    pub fn kind(&self) -> &str {
        match self {
            ClientError::MissingToken => "missing_token",
            ClientError::Usage(_) => "usage",
            ClientError::Transport(_) => "transport",
            ClientError::Http { error, .. } => error,
        }
    }

    /// The human-readable message of the failure.
    pub fn message(&self) -> String {
        match self {
            ClientError::MissingToken => {
                "no token configured: set HODEI_ARTIFACTS_TOKEN".to_string()
            }
            ClientError::Usage(message) => message.clone(),
            ClientError::Transport(message) => message.clone(),
            ClientError::Http { message, .. } => message.clone(),
        }
    }

    /// The process exit code of the failure: `1` for usage and transport
    /// failures (nothing was answered), `2` for an HTTP 4xx answer and
    /// `3` for an HTTP 5xx answer. A 404 is a 4xx answer like any other:
    /// it says the thing is not there, and it is never read as an empty
    /// success.
    pub fn exit_code(&self) -> i32 {
        match self {
            ClientError::MissingToken | ClientError::Usage(_) | ClientError::Transport(_) => 1,
            ClientError::Http { status, .. } if *status < 500 => 2,
            ClientError::Http { .. } => 3,
        }
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::Http {
                status, message, ..
            } => write!(formatter, "HTTP {status}: {message}"),
            other => write!(formatter, "{}", other.message()),
        }
    }
}

impl std::error::Error for ClientError {}

/// A client of the served read profile, bound to one base URL, one
/// credential and one `x-request-id`.
///
/// Build one client per invocation: the correlation belongs to the
/// invocation, and reusing a client would reuse its correlation.
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    token: String,
    request_id: String,
}

impl Client {
    /// A client for `base_url` authenticated with `token`.
    ///
    /// An empty or blank token is refused here, before any request can
    /// exist: a client that cannot authenticate is not built.
    pub fn new(base_url: &str, token: &str) -> Result<Self, ClientError> {
        let token = token.trim();
        if token.is_empty() {
            return Err(ClientError::MissingToken);
        }
        let base_url = base_url.trim().trim_end_matches('/');
        if base_url.is_empty() {
            return Err(ClientError::Usage("base url is empty".to_string()));
        }
        Ok(Self {
            http: reqwest::Client::new(),
            base_url: base_url.to_string(),
            token: token.to_string(),
            request_id: uuid::Uuid::new_v4().to_string(),
        })
    }

    /// Replace the generated `x-request-id` with a caller-chosen one.
    ///
    /// The value travels as the `x-request-id` header of every request
    /// this client sends and is the correlation its HTTP errors keep.
    #[must_use]
    pub fn with_request_id(mut self, request_id: impl Into<String>) -> Self {
        self.request_id = request_id.into();
        self
    }

    /// The `x-request-id` this client sends with every request.
    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    /// The base URL this client sends its requests to.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// `GET /api/v1/capabilities`: what this deployment serves.
    pub async fn capabilities(&self) -> Result<String, ClientError> {
        self.get("/api/v1/capabilities", &[]).await
    }

    /// `GET /api/v1/search` with the pairs the caller names, passed
    /// through untouched: the server decides which filters exist and
    /// answers `400` for one it does not know.
    pub async fn search(&self, params: &[(String, String)]) -> Result<String, ClientError> {
        self.get("/api/v1/search", params).await
    }

    /// `GET /api/v1/catalog/repositories`: the repositories of the
    /// caller's account that the caller may read.
    pub async fn repositories(&self) -> Result<String, ClientError> {
        self.get("/api/v1/catalog/repositories", &[]).await
    }

    /// The detail of one catalog repository: its effective, redacted
    /// configuration, served at
    /// `GET /api/v1/catalog/repositories/{name}/configuration`. That is
    /// the per-repository detail read the served contract declares; the
    /// bare `…/repositories/{name}` path is not served.
    pub async fn repository(&self, name: &str) -> Result<String, ClientError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(ClientError::Usage("repository name is empty".to_string()));
        }
        let path = format!(
            "/api/v1/catalog/repositories/{}/configuration",
            encode_segment(name)
        );
        self.get(&path, &[]).await
    }

    /// `GET /api/v1/evidence/{id}`: one piece of evidence with its
    /// traceability.
    pub async fn evidence(&self, id: &str) -> Result<String, ClientError> {
        let id = id.trim();
        if id.is_empty() {
            return Err(ClientError::Usage(
                "evidence identifier is empty".to_string(),
            ));
        }
        let path = format!("/api/v1/evidence/{}", encode_segment(id));
        self.get(&path, &[]).await
    }

    /// `POST /api/v1/investigations` with `body` sent verbatim.
    ///
    /// The body is checked to be JSON and then sent byte for byte: no
    /// parameter is added, renamed or dropped on the way. When the
    /// deployment does not serve the investigation surface the answer
    /// is a plain `404`, and this client reports it as the HTTP error
    /// it is.
    pub async fn investigate(&self, body: &str) -> Result<String, ClientError> {
        if body.trim().is_empty() {
            return Err(ClientError::Usage("investigate body is empty".to_string()));
        }
        serde_json::from_str::<serde_json::Value>(body).map_err(|error| {
            ClientError::Usage(format!("investigate body is not valid JSON: {error}"))
        })?;
        let url = format!("{}/api/v1/investigations", self.base_url);
        let request = self
            .http
            .post(&url)
            .bearer_auth(&self.token)
            .header("x-request-id", &self.request_id)
            .header("content-type", "application/json")
            .body(body.to_string());
        self.execute(request).await
    }

    async fn get(&self, path: &str, query: &[(String, String)]) -> Result<String, ClientError> {
        let url = format!("{}{path}", self.base_url);
        let request = self
            .http
            .get(&url)
            .query(query)
            .bearer_auth(&self.token)
            .header("x-request-id", &self.request_id);
        self.execute(request).await
    }

    async fn execute(&self, request: reqwest::RequestBuilder) -> Result<String, ClientError> {
        let response = request
            .send()
            .await
            .map_err(|error| ClientError::Transport(error.to_string()))?;
        let status = response.status().as_u16();
        let header_correlation = response
            .headers()
            .get("x-request-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let text = response
            .text()
            .await
            .map_err(|error| ClientError::Transport(error.to_string()))?;
        if (200..300).contains(&status) {
            return Ok(text);
        }
        Err(parse_http_error(
            status,
            &text,
            header_correlation,
            &self.request_id,
        ))
    }
}

/// Read a served error body into a typed HTTP error.
///
/// The served body is JSON text (`{"error": …, "message": …}`) carried
/// as `text/plain`; a body that is not that object still yields an error
/// with the status, the raw text as the message and the correlation of
/// the invocation.
fn parse_http_error(
    status: u16,
    body: &str,
    header_correlation: Option<String>,
    sent_request_id: &str,
) -> ClientError {
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
    let field = |name: &str| {
        parsed
            .as_ref()
            .and_then(|value| value.get(name))
            .and_then(|value| value.as_str())
            .map(str::to_string)
    };
    let error = field("error").unwrap_or_else(|| "http_error".to_string());
    let raw = body.trim();
    let message = field("message").unwrap_or_else(|| {
        if raw.is_empty() {
            format!("HTTP {status}")
        } else {
            raw.to_string()
        }
    });
    // An empty or blank value is absent at every step, so it never
    // short-circuits the fallbacks: a body carrying
    // `"correlation_id": ""` keeps the identifier this client sent
    // instead of reporting no correlation at all.
    let non_blank = |value: Option<String>| {
        value
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let correlation_id = non_blank(field("correlation_id"))
        .or_else(|| non_blank(header_correlation))
        .or_else(|| non_blank(Some(sent_request_id.to_string())));
    ClientError::Http {
        status,
        error,
        message,
        correlation_id,
    }
}

/// Percent-encode one value for a single URL path segment.
///
/// Only the unreserved characters travel as they are; every other byte
/// of the UTF-8 value is percent-encoded, so a name can never break out
/// of its segment and change the path the server sees.
fn encode_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::{Client, ClientError, encode_segment};

    #[test]
    fn path_segments_keep_unreserved_and_encode_the_rest() {
        assert_eq!(encode_segment("plain-name_1.x~y"), "plain-name_1.x~y");
        assert_eq!(encode_segment("my repo/x"), "my%20repo%2Fx");
        assert_eq!(encode_segment("a?b#c"), "a%3Fb%23c");
    }

    #[test]
    fn a_client_without_a_token_is_not_built() {
        for token in ["", "   "] {
            let error = Client::new("http://127.0.0.1:9", token)
                .err()
                .expect("an empty token refuses the client");
            assert_eq!(error, ClientError::MissingToken);
            assert_eq!(error.exit_code(), 1);
        }
    }

    #[test]
    fn exit_codes_follow_the_http_class() {
        let http = |status: u16| ClientError::Http {
            status,
            error: "kind".to_string(),
            message: "message".to_string(),
            correlation_id: None,
        };
        assert_eq!(http(401).exit_code(), 2);
        assert_eq!(http(403).exit_code(), 2);
        assert_eq!(http(404).exit_code(), 2);
        assert_eq!(http(500).exit_code(), 3);
        assert_eq!(http(503).exit_code(), 3);
        assert_eq!(ClientError::Transport("down".to_string()).exit_code(), 1);
        assert_eq!(ClientError::Usage("bad".to_string()).exit_code(), 1);
    }
}
