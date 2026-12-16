//! Contract tests of the thin terminal client against a stub server.
//!
//! The stub is a minimal HTTP/1.1 server on a loopback port owned by
//! this test file: `wiremock` is declared in the workspace dependencies
//! but is not in the lockfile, and this crate must resolve offline
//! without adding network. The stub records every request it receives
//! (request line, headers, body) and answers one programmed response,
//! which is all the passthrough contract needs to be proven against.

use hodei_artifacts_cli::{Client, ClientError};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command as ProcessCommand;
use tokio::task::JoinHandle;

/// One request exactly as the stub received it.
#[derive(Debug)]
struct Recorded {
    request_line: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Recorded {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// The stub server: a programmed answer and the record of what arrived.
struct Stub {
    base_url: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
    _task: JoinHandle<()>,
}

impl Stub {
    fn count(&self) -> usize {
        self.requests.lock().expect("stub lock").len()
    }

    fn last(&self) -> Recorded {
        let guard = self.requests.lock().expect("stub lock");
        let last = guard.last().expect("at least one request");
        Recorded {
            request_line: last.request_line.clone(),
            headers: last.headers.clone(),
            body: last.body.clone(),
        }
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

/// Start a stub that answers every connection with the same programmed
/// response and records each request.
async fn start_stub(status: u16, body: &str, content_type: &str) -> Stub {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stub binds a loopback port");
    let port = listener.local_addr().expect("stub address").port();
    let requests: Arc<Mutex<Vec<Recorded>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let answer_body = body.to_string();
    let answer_type = content_type.to_string();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let recorded = Arc::clone(&recorded);
            let answer_body = answer_body.clone();
            let answer_type = answer_type.clone();
            tokio::spawn(async move {
                let Some(request) = read_request(&mut stream).await else {
                    return;
                };
                recorded.lock().expect("stub lock").push(request);
                let response = format!(
                    "HTTP/1.1 {status} {}\r\nContent-Type: {answer_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer_body}",
                    reason_phrase(status),
                    answer_body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    Stub {
        base_url: format!("http://127.0.0.1:{port}"),
        requests,
        _task: task,
    }
}

/// Read one HTTP request: headers up to the blank line, then exactly
/// the `Content-Length` body bytes.
async fn read_request(stream: &mut TcpStream) -> Option<Recorded> {
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = find_subsequence(&buffer, b"\r\n\r\n") {
            break end;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next()?.to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_lowercase();
            let value = value.trim().to_string();
            if name == "content-length" {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    let body_start = header_end + 4;
    while buffer.len() < body_start + content_length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body_end = (body_start + content_length).min(buffer.len());
    Some(Recorded {
        request_line,
        headers,
        body: String::from_utf8_lossy(&buffer[body_start..body_end]).into_owned(),
    })
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Run the compiled binary with a controlled environment and stdin.
async fn run_binary(
    args: &[&str],
    token: Option<&str>,
    base_url: &str,
    stdin_data: Option<&str>,
) -> (i32, String, String) {
    let mut command = ProcessCommand::new(env!("CARGO_BIN_EXE_hodei-artifacts-cli"));
    command
        .args(args)
        .env("HODEI_ARTIFACTS_BASE_URL", base_url)
        .stdin(if stdin_data.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    match token {
        Some(token) => {
            command.env("HODEI_ARTIFACTS_TOKEN", token);
        }
        None => {
            command.env_remove("HODEI_ARTIFACTS_TOKEN");
        }
    }
    let mut child = command.spawn().expect("the cli binary starts");
    if let Some(data) = stdin_data {
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin.write_all(data.as_bytes()).await.expect("stdin write");
        drop(stdin);
    }
    let output = child.wait_with_output().await.expect("the cli binary ends");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn client_for(stub: &Stub) -> Client {
    Client::new(&stub.base_url, "test-token").expect("client with a token")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn success_body_passes_through_with_auth_and_correlation() {
    let stub = start_stub(200, "{\"served\":true}", "application/json").await;
    let client = client_for(&stub);
    let body = client.capabilities().await.expect("the call succeeds");
    assert_eq!(body, "{\"served\":true}");
    let request = stub.last();
    assert!(request.request_line.starts_with("GET /api/v1/capabilities"));
    assert_eq!(request.header("authorization"), Some("Bearer test-token"));
    assert_eq!(
        request.header("x-request-id"),
        Some(client.request_id()),
        "the client sends its own correlation identifier"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_pairs_pass_through_untouched() {
    let stub = start_stub(200, "{\"hits\":[]}", "application/json").await;
    let client = client_for(&stub);
    let params = vec![
        ("text".to_string(), "abc".to_string()),
        ("limit".to_string(), "5".to_string()),
    ];
    client.search(&params).await.expect("the call succeeds");
    let request = stub.last();
    assert!(request.request_line.contains("/api/v1/search?"));
    assert!(request.request_line.contains("text=abc"));
    assert!(request.request_line.contains("limit=5"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repository_name_is_encoded_into_its_segment() {
    let stub = start_stub(200, "{\"repository\":\"x\"}", "application/json").await;
    let client = client_for(&stub);
    client
        .repository("my repo/x")
        .await
        .expect("the call succeeds");
    let request = stub.last();
    assert!(
        request
            .request_line
            .contains("/api/v1/catalog/repositories/my%20repo%2Fx/configuration"),
        "unexpected request line: {}",
        request.request_line
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_401_and_403_are_typed_http_errors() {
    for status in [401u16, 403] {
        let stub = start_stub(
            status,
            "{\"error\":\"denied-kind\",\"message\":\"the served message\"}",
            "text/plain; charset=utf-8",
        )
        .await;
        let client = client_for(&stub);
        let error = client.capabilities().await.expect_err("the call fails");
        assert_eq!(error.status(), Some(status));
        assert_eq!(error.kind(), "denied-kind");
        assert_eq!(error.message(), "the served message");
        assert_eq!(error.exit_code(), 2, "an HTTP 4xx answer exits 2");
    }
}

/// Mutant (a): reading a 404 as an empty success. The investigation
/// surface is not mounted on deployments without it, and the answer is
/// a plain 404: the client must report that 404, never an empty body
/// with exit 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_404_is_an_error_never_an_empty_success() {
    let stub = start_stub(
        404,
        "{\"error\":\"absence\",\"message\":\"not found\"}",
        "text/plain; charset=utf-8",
    )
    .await;
    let client = client_for(&stub);
    let error = client
        .evidence("ev-1")
        .await
        .expect_err("a 404 is an error, not an empty page");
    assert_eq!(error.status(), Some(404));
    assert_eq!(error.exit_code(), 2);
}

/// Mutant (b): discarding the correlation of an error. A 5xx error must
/// keep the correlation of the invocation, whether the body carries it
/// or only the client knows the identifier it sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_5xx_keeps_the_correlation_of_the_error() {
    let stub = start_stub(
        503,
        "{\"error\":\"unavailable\",\"message\":\"down\",\"correlation_id\":\"corr-from-body\"}",
        "text/plain; charset=utf-8",
    )
    .await;
    let client = client_for(&stub);
    let error = client.repositories().await.expect_err("the call fails");
    assert_eq!(error.status(), Some(503));
    assert_eq!(error.exit_code(), 3, "an HTTP 5xx answer exits 3");
    assert_eq!(error.correlation_id(), Some("corr-from-body"));

    let stub = start_stub(
        500,
        "{\"error\":\"indeterminate\",\"message\":\"internal error\"}",
        "text/plain; charset=utf-8",
    )
    .await;
    let client = client_for(&stub);
    let sent = client.request_id().to_string();
    let error = client.repositories().await.expect_err("the call fails");
    assert_eq!(
        error.correlation_id(),
        Some(sent.as_str()),
        "with no correlation in the body, the sent identifier is kept"
    );
}

/// Mutant (c): sending a request without a token. A client without a
/// credential is not built, and the stub must see no traffic at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_token_no_request_is_sent() {
    let stub = start_stub(200, "{}", "application/json").await;
    let error = Client::new(&stub.base_url, "")
        .err()
        .expect("an empty token refuses the client");
    assert_eq!(error, ClientError::MissingToken);
    assert_eq!(stub.count(), 0, "no request reached the stub");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn investigate_sends_the_body_verbatim() {
    let stub = start_stub(200, "{\"report\":{}}", "application/json").await;
    let client = client_for(&stub);
    let body = "{\"subject\":\"hrn:artifact:x\",\"question\":\"why?\"}";
    client.investigate(body).await.expect("the call succeeds");
    let request = stub.last();
    assert!(
        request
            .request_line
            .starts_with("POST /api/v1/investigations")
    );
    assert_eq!(request.body, body, "the body arrives byte for byte");
    assert_eq!(request.header("content-type"), Some("application/json"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_success_writes_the_body_verbatim_to_stdout() {
    let stub = start_stub(200, "{\"served\":true}", "application/json").await;
    let (code, stdout, stderr) =
        run_binary(&["capabilities"], Some("test-token"), &stub.base_url, None).await;
    assert_eq!(code, 0);
    assert_eq!(stdout, "{\"served\":true}");
    assert_eq!(stderr, "", "no progress without --verbose");
}

/// Mutant (a) at the binary boundary: the investigation surface off is
/// a truthful 404, and the binary must exit 2 with empty stdout, never
/// an empty success.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_investigate_404_exits_2_with_empty_stdout() {
    let stub = start_stub(
        404,
        "{\"error\":\"absence\",\"message\":\"not found\"}",
        "text/plain; charset=utf-8",
    )
    .await;
    let (code, stdout, stderr) = run_binary(
        &["investigate"],
        Some("test-token"),
        &stub.base_url,
        Some("{\"subject\":\"hrn:artifact:x\"}"),
    )
    .await;
    assert_eq!(code, 2);
    assert_eq!(stdout, "");
    let error: serde_json::Value =
        serde_json::from_str(&stderr).expect("stderr carries one JSON error object");
    assert_eq!(error["status"], 404);
    assert_eq!(error["error"], "absence");
    assert_eq!(error["message"], "not found");
    assert!(
        error["correlation_id"].is_string(),
        "the error keeps the correlation of the invocation: {error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_5xx_exits_3_with_the_error_json_on_stderr() {
    let stub = start_stub(
        503,
        "{\"error\":\"unavailable\",\"message\":\"down\",\"correlation_id\":\"corr-503\"}",
        "text/plain; charset=utf-8",
    )
    .await;
    let (code, stdout, stderr) =
        run_binary(&["repositories"], Some("test-token"), &stub.base_url, None).await;
    assert_eq!(code, 3);
    assert_eq!(stdout, "");
    let error: serde_json::Value =
        serde_json::from_str(&stderr).expect("stderr carries one JSON error object");
    assert_eq!(error["status"], 503);
    assert_eq!(error["correlation_id"], "corr-503");
}

/// Mutant (c) at the binary boundary: with no credential in the
/// environment the binary refuses to send anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_without_token_exits_1_and_sends_nothing() {
    let stub = start_stub(200, "{}", "application/json").await;
    let (code, stdout, stderr) = run_binary(&["capabilities"], None, &stub.base_url, None).await;
    assert_eq!(code, 1);
    assert_eq!(stdout, "");
    let error: serde_json::Value =
        serde_json::from_str(&stderr).expect("stderr carries one JSON error object");
    assert_eq!(error["error"], "missing_token");
    assert_eq!(stub.count(), 0, "no request reached the stub");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_invalid_arguments_exit_1_and_send_nothing() {
    let stub = start_stub(200, "{}", "application/json").await;
    let cases: Vec<Vec<&str>> = vec![
        vec!["no-such-command"],
        vec!["repository"],
        vec!["evidence"],
        vec!["search", "no-equals-sign"],
        vec!["search", "=empty-key"],
        vec!["capabilities", "extra"],
        vec!["--token", "secret", "capabilities"],
    ];
    for args in cases {
        let (code, stdout, _) = run_binary(&args, Some("test-token"), &stub.base_url, None).await;
        assert_eq!(code, 1, "args {args:?} must be refused as usage");
        assert_eq!(stdout, "", "args {args:?} must not write stdout");
    }
    assert_eq!(stub.count(), 0, "no refused invocation reached the stub");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_investigate_reads_stdin_and_file_verbatim() {
    let stub = start_stub(200, "{\"report\":{}}", "application/json").await;
    let from_stdin = "{\"subject\":\"hrn:artifact:stdin\"}";
    let (code, stdout, _) = run_binary(
        &["investigate"],
        Some("test-token"),
        &stub.base_url,
        Some(from_stdin),
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(stdout, "{\"report\":{}}");
    assert_eq!(stub.last().body, from_stdin);

    let from_file = "{\"subject\":\"hrn:artifact:file\"}";
    let path = std::env::temp_dir().join(format!(
        "hodei-artifacts-cli-investigate-{}.json",
        std::process::id()
    ));
    std::fs::write(&path, from_file).expect("the body file is written");
    let path_arg = path.to_string_lossy().into_owned();
    let (code, _, _) = run_binary(
        &["investigate", &path_arg],
        Some("test-token"),
        &stub.base_url,
        None,
    )
    .await;
    let _ = std::fs::remove_file(&path);
    assert_eq!(code, 0);
    assert_eq!(stub.last().body, from_file);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_verbose_progress_stays_on_stderr() {
    let stub = start_stub(200, "{\"served\":true}", "application/json").await;
    let (code, stdout, stderr) = run_binary(
        &["--verbose", "capabilities"],
        Some("test-token"),
        &stub.base_url,
        None,
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(stdout, "{\"served\":true}");
    assert!(
        stderr.contains("GET") && stderr.contains("/api/v1/capabilities"),
        "the progress line names the request: {stderr}"
    );
    assert!(stderr.contains("x-request-id:"), "stderr: {stderr}");
}

/// Mutant: passing an empty body `correlation_id` through as the
/// correlation. An empty or blank value counts as absent, so the
/// fallbacks run and the identifier this client sent is kept, both in
/// the typed error and in the JSON the binary writes to `stderr`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_body_correlation_keeps_the_sent_identifier() {
    for blank in ["", "   "] {
        let body = serde_json::json!({
            "error": "unavailable",
            "message": "down",
            "correlation_id": blank,
        })
        .to_string();
        let stub = start_stub(503, &body, "text/plain; charset=utf-8").await;
        let client = Client::new(&stub.base_url, "test-token")
            .expect("client with a token")
            .with_request_id("sent-correlation-1");
        let error = client.capabilities().await.expect_err("the call fails");
        assert_eq!(error.status(), Some(503));
        assert_eq!(
            error.correlation_id(),
            Some("sent-correlation-1"),
            "a blank body correlation ({blank:?}) must not hide the sent identifier"
        );
    }
}

/// The same mutant at the binary boundary, with `--verbose`: `stdout`
/// stays empty, the progress line comes first on `stderr` and the only
/// JSON error object is the last line, keeping the sent identifier.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_empty_body_correlation_keeps_the_sent_identifier_on_stderr() {
    let stub = start_stub(
        503,
        "{\"error\":\"unavailable\",\"message\":\"down\",\"correlation_id\":\"\"}",
        "text/plain; charset=utf-8",
    )
    .await;
    let (code, stdout, stderr) = run_binary(
        &["--verbose", "capabilities"],
        Some("test-token"),
        &stub.base_url,
        None,
    )
    .await;
    assert_eq!(code, 3);
    assert_eq!(stdout, "");
    assert_eq!(
        stderr.lines().count(),
        2,
        "verbose+error: progress line first, then the only JSON error: {stderr}"
    );
    let progress = stderr.lines().next().expect("a progress line");
    let sent = progress
        .split("x-request-id: ")
        .nth(1)
        .expect("the progress line names the sent identifier")
        .trim_end_matches(')');
    let last = stderr.lines().last().expect("the JSON error line");
    let error: serde_json::Value =
        serde_json::from_str(last).expect("the last stderr line is the JSON error");
    assert_eq!(error["status"], 503);
    assert_eq!(
        error["correlation_id"], sent,
        "an empty body correlation keeps the sent identifier"
    );
}

/// Mutant: accepting the last `--base-url` (or a repeated `--verbose`)
/// in silence. A repeated global flag is incoherent: the invocation is
/// refused as usage with exit 1 and no request is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_duplicate_flags_exit_1_and_send_nothing() {
    let stub = start_stub(200, "{}", "application/json").await;
    let cases: Vec<Vec<String>> = vec![
        vec![
            "--base-url".to_string(),
            stub.base_url.clone(),
            "--base-url".to_string(),
            stub.base_url.clone(),
            "capabilities".to_string(),
        ],
        vec![
            format!("--base-url={}", stub.base_url),
            "--base-url".to_string(),
            stub.base_url.clone(),
            "capabilities".to_string(),
        ],
        vec![
            "--verbose".to_string(),
            "--verbose".to_string(),
            "capabilities".to_string(),
        ],
        vec![
            "--verbose".to_string(),
            "capabilities".to_string(),
            "--verbose".to_string(),
        ],
        vec![
            "capabilities".to_string(),
            "--verbose".to_string(),
            "--verbose".to_string(),
        ],
    ];
    for args in &cases {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, stdout, stderr) =
            run_binary(&refs, Some("test-token"), &stub.base_url, None).await;
        assert_eq!(code, 1, "args {args:?} must be refused as usage: {stderr}");
        assert_eq!(stdout, "", "args {args:?} must not write stdout");
        let error: serde_json::Value =
            serde_json::from_str(stderr.trim()).expect("stderr carries one JSON error object");
        assert_eq!(error["error"], "usage", "args {args:?}: {error}");
        assert!(
            error["message"]
                .as_str()
                .is_some_and(|message| message.contains("given more than once")),
            "args {args:?} must name the repeated flag: {error}"
        );
    }
    assert_eq!(stub.count(), 0, "no refused invocation reached the stub");
}
