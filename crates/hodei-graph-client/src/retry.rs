//! The transient-failure retry policy of the reads on the publication
//! path (HSP-334).
//!
//! At 1M assets the 1M-scale run showed publish failing 28% with 503
//! while the guarded write itself never exhausted its conflict budget:
//! the failures were IMMEDIATE single-trip gRPC errors (one in ~25 calls
//! under a loaded Alpha) compounded by the ~7-8 sequential round trips
//! of the publication path — `P(fail) = 1-(1-p)^8 ~ 28%`. The cure is
//! not a bigger budget anywhere: it is a NARROW retry on the reads only,
//! for the codes the protocol itself calls transient, with a short
//! backoff that desynchronizes the retriers.
//!
//! The policy is deliberately fail-safe:
//!
//! - ONLY [`TRANSIENT_CODES`] (`Unavailable`, `ResourceExhausted`) and
//!   the transport failures ([`GraphClientError::Connect`],
//!   [`GraphClientError::ConnectTimeout`]) retry. Anything else —
//!   `Aborted` (the guarded write owns it and its own budget),
//!   `Forbidden`, `NotFound`, `InvalidArgument`, every domain error —
//!   surfaces immediately, exactly as before.
//! - The client-side deadline (`RequestTimeout`) is NOT retried: it is
//!   the signature of a query too expensive for the Alpha (the
//!   search_text collapse of HSP-334), and retrying it would multiply
//!   the very load the server cannot carry instead of exposing it.
//! - The budget is 3 retries per call with a 25 ms doubling backoff
//!   capped at 400 ms. When the budget is spent the caller receives the
//!   error it would have received with no retry at all: the failure
//!   mode is unchanged, only its probability shrinks.
//!
//! The decision functions are pure and the runner takes the pause clock
//! through [`PauseClock`], so the whole schedule is testable without a
//! server and without real time.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use tokio::time::sleep;
use tracing::debug;

use crate::error::GraphClientError;

/// The tonic status codes that are OBJECTIVELY transient: the server
/// answered in the protocol's own vocabulary that trying again later is
/// the expected remedy. `Unavailable` is the loaded Alpha shedding a
/// request; `ResourceExhausted` is the server saying it is out of
/// budget for now. Every other code is either a definitive answer
/// (`NotFound`, `PermissionDenied`, `InvalidArgument`), a domain fact,
/// or `Aborted` — which the guarded write owns through its own
/// conflict-driven budget, and which this policy must never touch.
pub const TRANSIENT_CODES: [tonic::Code; 2] =
    [tonic::Code::Unavailable, tonic::Code::ResourceExhausted];

/// The base delay of the read-retry backoff; it doubles per retry.
const RETRY_BASE: Duration = Duration::from_millis(25);

/// The backoff ceiling. With [`MAX_TRANSIENT_RETRIES`] = 3 the schedule
/// (25/50/100 ms) never reaches it; the cap binds the parameter space so
/// a future budget widening cannot outgrow the caller's patience.
const RETRY_CAP: Duration = Duration::from_millis(400);

/// How many retries one read may spend after its first failure: four
/// attempts in total, at most ~175 ms of waiting. A read that still
/// fails after that surfaces its error immediately — the caller sees
/// the same failure it would have seen with no retry at all.
const MAX_TRANSIENT_RETRIES: usize = 3;

/// The ceiling of the jitter added on top of the policy delay, so a
/// herd of retriers does not retry in lockstep (the same prescription
/// the guarded write follows).
const JITTER_MILLIS: u64 = 25;

/// Whether the failure is objectively transient: safe to retry because
/// the protocol or the transport itself says the answer may differ on
/// another attempt, and retrying cannot change the outcome of the
/// operation (a read by key is idempotent by construction). Anything
/// not named here is definitive and must surface at once.
pub fn is_transient(error: &GraphClientError) -> bool {
    match error {
        GraphClientError::Request { source, .. } => TRANSIENT_CODES.contains(&source.code()),
        GraphClientError::Connect { .. } | GraphClientError::ConnectTimeout { .. } => true,
        _ => false,
    }
}

/// The delay to wait before retrying, or `None` when the failure must
/// surface: because it is not transient, or because the budget is spent
/// (`failures` is the 1-based count of failed attempts INCLUDING the
/// one just observed). Pure and deterministic — the jitter is the
/// runner's business, so the schedule is exactly assertable.
pub fn retry_after(error: &GraphClientError, failures: usize) -> Option<Duration> {
    if !is_transient(error) || failures > MAX_TRANSIENT_RETRIES {
        return None;
    }
    let exponential = RETRY_BASE * (1u32 << failures.saturating_sub(1));
    Some(exponential.min(RETRY_CAP))
}

/// The gRPC status code the failure carries, when the server answered
/// with a protocol status; `None` for transport and non-protocol
/// failures. This is the evidence the 503 body does not carry and the
/// boundary log must (HSP-334: the 1M run had no alpha logs to say WHICH
/// code the loaded Alpha was answering).
pub fn grpc_code(error: &GraphClientError) -> Option<tonic::Code> {
    match error {
        GraphClientError::Request { source, .. } => Some(source.code()),
        _ => None,
    }
}

/// The name of the status code, spelled the way the gRPC status spells
/// it (the snake_case of the variant, the convention tonic's own
/// `Display` follows). The boundary log names the code explicitly so a
/// load run can be diagnosed from its logs alone.
pub fn code_name(code: tonic::Code) -> &'static str {
    match code {
        tonic::Code::Ok => "ok",
        tonic::Code::Cancelled => "cancelled",
        tonic::Code::Unknown => "unknown",
        tonic::Code::InvalidArgument => "invalid_argument",
        tonic::Code::DeadlineExceeded => "deadline_exceeded",
        tonic::Code::NotFound => "not_found",
        tonic::Code::AlreadyExists => "already_exists",
        tonic::Code::PermissionDenied => "permission_denied",
        tonic::Code::ResourceExhausted => "resource_exhausted",
        tonic::Code::FailedPrecondition => "failed_precondition",
        tonic::Code::Aborted => "aborted",
        tonic::Code::OutOfRange => "out_of_range",
        tonic::Code::Unimplemented => "unimplemented",
        tonic::Code::Internal => "internal",
        tonic::Code::Unavailable => "unavailable",
        tonic::Code::DataLoss => "data_loss",
        tonic::Code::Unauthenticated => "unauthenticated",
    }
}

/// The message underneath the failure: the server's status text (code
/// and message) for a protocol error, the typed failure's own text for
/// everything else. No secrets take part — the client crate redacts
/// credentials from every message — and no query or payload bodies.
pub fn grpc_detail(error: &GraphClientError) -> String {
    match error {
        GraphClientError::Request { source, .. } => {
            format!("{}: {}", code_name(source.code()), source.message())
        }
        other => other.to_string(),
    }
}

/// How the runner waits between retries. The production clock is
/// tokio's timer with the desynchronization jitter on top; the unit
/// tests inject a virtual one, which is what makes the backoff
/// schedule observable EXACTLY as the policy declares it, without real
/// time and without jitter noise.
pub(crate) trait PauseClock: Send + Sync {
    /// Waits at least the given delay (the production clock adds a
    /// small jitter; a virtual clock may advance time past it at once).
    fn pause(&self, delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

struct TokioPause;

impl PauseClock for TokioPause {
    fn pause(&self, delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(sleep(jittered(delay)))
    }
}

/// Runs one read under the transient retry policy: the first failure
/// that [`is_transient`] names retryable waits [`retry_after`] (with a
/// small jitter on top) and calls the operation again; a definitive
/// failure surfaces immediately; a transient failure whose budget is
/// spent surfaces its LAST error, unchanged. On success the answer is
/// the operation's own.
pub async fn retry_transient<T, F, Fut>(operation: F) -> Result<T, GraphClientError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, GraphClientError>> + Send,
{
    retry_transient_on(operation, &TokioPause).await
}

/// [`retry_transient`] with an injected pause clock: the testable core.
pub(crate) async fn retry_transient_on<T, F, Fut, C>(
    mut operation: F,
    clock: &C,
) -> Result<T, GraphClientError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, GraphClientError>> + Send,
    C: PauseClock,
{
    let mut retries = 0usize;
    loop {
        match operation().await {
            Ok(value) => return Ok(value),
            Err(error) => {
                let Some(delay) = retry_after(&error, retries + 1) else {
                    return Err(error);
                };
                debug!(
                    retry = retries + 1,
                    delay_ms = delay.as_millis() as u64,
                    code = grpc_code(&error).map(code_name).unwrap_or("transport"),
                    "the graph call failed transiently; the publication path retries"
                );
                clock.pause(delay).await;
                retries += 1;
            }
        }
    }
}

/// The small jitter on top of the policy delay: concurrent losers of
/// one loaded instant must not retry in lockstep, or every retry wave
/// lands together and the Alpha never gets a chance to drain.
fn jittered(delay: Duration) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    delay + Duration::from_millis((nanos as u64) % JITTER_MILLIS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{GraphClientConfig, GraphTlsConfig};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A protocol failure with the given code, the shape the reads of
    /// the publication path receive from the client.
    fn request(code: tonic::Code) -> GraphClientError {
        GraphClientError::Request {
            phase: "query",
            source: tonic::Status::new(code, "the alpha is busy"),
        }
    }

    /// A real deadline error, the only way to build one: `Elapsed` has
    /// no public constructor, but a zero timeout against a pending
    /// future produces one from the timer itself.
    async fn an_elapsed() -> tokio::time::error::Elapsed {
        tokio::time::timeout(Duration::ZERO, std::future::pending::<()>())
            .await
            .expect_err("a zero timeout against a pending future always elapses")
    }

    /// The plaintext configuration pointed at a port: the same shape
    /// the connect tests use.
    fn plaintext_config(endpoint: &str, connect_timeout_ms: u64) -> GraphClientConfig {
        GraphClientConfig {
            endpoint: endpoint.to_owned(),
            tls: GraphTlsConfig {
                enabled: false,
                ca_cert_path: None,
                client_cert_path: None,
                client_key_path: None,
                server_name: None,
            },
            credentials: None,
            connect_timeout_ms,
            request_timeout_ms: connect_timeout_ms,
            namespace: 0,
        }
    }

    /// The whole code matrix: ONLY the two transient codes retry; the
    /// definitive answers, the guard's domain and the configuration
    /// failures never do. `Unavailable` and `ResourceExhausted` retry;
    /// `Aborted` does NOT (the guard owns it); `NotFound`,
    /// `PermissionDenied` (Forbidden) and `InvalidArgument` do NOT.
    #[test]
    fn the_code_matrix_retries_only_the_transient_codes() {
        let retryable = [tonic::Code::Unavailable, tonic::Code::ResourceExhausted];
        let definitive = [
            tonic::Code::Aborted,
            tonic::Code::NotFound,
            tonic::Code::PermissionDenied,
            tonic::Code::InvalidArgument,
            tonic::Code::Internal,
            tonic::Code::Unknown,
            tonic::Code::Cancelled,
            tonic::Code::DeadlineExceeded,
            tonic::Code::Unauthenticated,
            tonic::Code::Unimplemented,
            tonic::Code::AlreadyExists,
            tonic::Code::FailedPrecondition,
            tonic::Code::DataLoss,
            tonic::Code::OutOfRange,
        ];
        for code in retryable {
            assert!(
                is_transient(&request(code)),
                "{code:?} is declared transient and must retry"
            );
        }
        for code in definitive {
            assert!(
                !is_transient(&request(code)),
                "{code:?} is definitive and must NOT retry"
            );
        }
    }

    /// The transport failures are transient (a refused or timed-out
    /// connection may succeed on another attempt); the client-side
    /// deadline of an expensive query is NOT (retrying it would
    /// multiply the load the Alpha cannot carry); the login failure is
    /// definitive. The connect failure is a REAL one: the client
    /// dialing a port nothing listens on.
    #[tokio::test]
    async fn transport_failures_are_transient_and_deadline_failures_are_not() {
        let connect = crate::client::GraphClient::connect(plaintext_config("127.0.0.1:1", 500))
            .await
            .expect_err("a closed port must fail the connect");
        let GraphClientError::Connect { .. } = connect else {
            panic!("a refused port must fail as Connect, got: {connect}");
        };
        assert!(is_transient(&connect), "a refused connect must retry");

        let connect_timeout = GraphClientError::ConnectTimeout {
            endpoint: "127.0.0.1:9080".to_owned(),
            ms: 400,
            source: an_elapsed().await,
        };
        assert!(
            is_transient(&connect_timeout),
            "a connect timeout must retry"
        );

        let request_timeout = GraphClientError::RequestTimeout {
            phase: "query",
            ms: 10_000,
            source: an_elapsed().await,
        };
        assert!(
            !is_transient(&request_timeout),
            "the client deadline of an expensive query must NOT retry (HSP-334: search_text)"
        );

        let login = GraphClientError::LoginRejected {
            userid: "user".to_owned(),
            detail: "wrong credentials".to_owned(),
        };
        assert!(!is_transient(&login), "a rejected login must NOT retry");
    }

    /// The backoff schedule, verified exactly against the injected
    /// failure count: 25 ms, 50 ms, 100 ms, then the budget is spent
    /// (three retries per call).
    #[test]
    fn the_backoff_schedule_doubles_and_stops_after_three_retries() {
        let unavailable = request(tonic::Code::Unavailable);
        assert_eq!(
            retry_after(&unavailable, 1),
            Some(Duration::from_millis(25))
        );
        assert_eq!(
            retry_after(&unavailable, 2),
            Some(Duration::from_millis(50))
        );
        assert_eq!(
            retry_after(&unavailable, 3),
            Some(Duration::from_millis(100))
        );
        assert_eq!(
            retry_after(&unavailable, 4),
            None,
            "after three retries the budget is spent"
        );
        assert_eq!(
            retry_after(&request(tonic::Code::NotFound), 1),
            None,
            "a definitive answer never earns a delay"
        );
    }

    /// The gRPC evidence the boundary log needs: the code and the
    /// message for a protocol answer, the transport's own text for a
    /// connect failure (a REAL one, from dialing a closed port). No
    /// credentials take part.
    #[tokio::test]
    async fn the_grpc_evidence_names_the_code_and_the_message() {
        let status = request(tonic::Code::Unavailable);
        assert_eq!(
            grpc_code(&status),
            Some(tonic::Code::Unavailable),
            "the boundary log must say WHICH code the server answered"
        );
        assert_eq!(
            grpc_detail(&status),
            "unavailable: the alpha is busy",
            "the boundary log must carry the server's message"
        );
        let connect = crate::client::GraphClient::connect(plaintext_config("127.0.0.1:1", 500))
            .await
            .expect_err("a closed port must fail the connect");
        assert_eq!(grpc_code(&connect), None);
        assert!(
            grpc_detail(&connect).contains("127.0.0.1:1"),
            "a transport failure names its endpoint: {}",
            grpc_detail(&connect)
        );
    }

    /// A virtual clock: it records the pauses the runner asks for and
    /// returns at once, so the schedule is observable exactly and the
    /// test costs no real time.
    #[derive(Default)]
    struct RecordedPause {
        pauses_ms: std::sync::Mutex<Vec<u64>>,
    }

    impl PauseClock for Arc<RecordedPause> {
        fn pause(&self, delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            self.pauses_ms
                .lock()
                .expect("the pause record must not be poisoned")
                .push(delay.as_millis() as u64);
            Box::pin(std::future::ready(()))
        }
    }

    /// The net effect (HSP-334): a read hit by TWO transient failures
    /// succeeds on the third attempt, waiting exactly the schedule. The
    /// injected failures stand for the single-trip gRPC errors the 1M
    /// run exposed; the recovered read stands for the publication that
    /// today leaves as a 503.
    #[tokio::test]
    async fn a_read_hit_by_transient_failures_recovers_with_the_exact_backoff() {
        let clock = Arc::new(RecordedPause::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let operation = || {
            let calls = calls.clone();
            async move {
                let call = calls.fetch_add(1, Ordering::SeqCst);
                if call < 2 {
                    Err(request(tonic::Code::Unavailable))
                } else {
                    Ok("settled")
                }
            }
        };
        let outcome = retry_transient_on(operation, &clock)
            .await
            .expect("two transient failures must not sink the read");
        assert_eq!(outcome, "settled");
        assert_eq!(calls.load(Ordering::SeqCst), 3, "three attempts in total");
        assert_eq!(
            clock.pauses_ms.lock().expect("the record").as_slice(),
            &[25, 50],
            "the backoff followed the exact schedule"
        );
    }

    /// A persistent transient failure spends the WHOLE budget and then
    /// surfaces its last error unchanged: the failure mode with the
    /// retry is the same one the caller already handles without it.
    #[tokio::test]
    async fn a_persistent_transient_failure_surfaces_its_last_error_after_the_budget() {
        let clock = Arc::new(RecordedPause::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let operation = || {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Err::<(), _>(request(tonic::Code::ResourceExhausted))
            }
        };
        let error = retry_transient_on(operation, &clock)
            .await
            .expect_err("a persistent failure must surface");
        assert!(is_transient(&error));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            4,
            "one attempt plus the three retries of the budget"
        );
        assert_eq!(
            clock.pauses_ms.lock().expect("the record").as_slice(),
            &[25, 50, 100]
        );
    }

    /// A definitive failure never costs a pause nor a second attempt:
    /// the retry cannot mask a real answer.
    #[tokio::test]
    async fn a_definitive_failure_surfaces_at_once_without_any_retry() {
        let clock = Arc::new(RecordedPause::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let operation = || {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Err::<(), _>(request(tonic::Code::NotFound))
            }
        };
        let error = retry_transient_on(operation, &clock)
            .await
            .expect_err("a definitive failure must surface");
        assert!(!is_transient(&error));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no second attempt");
        assert!(
            clock.pauses_ms.lock().expect("the record").is_empty(),
            "no pause was taken"
        );
    }
}
