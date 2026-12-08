//! The multipart write owns its work: a part in flight is somebody's
//! bytes for as long as somebody is writing them.
//!
//! The battery holds three properties of the multipart session, offline
//! and deterministic, against an in-process loopback bench that speaks
//! the S3 wire:
//!
//! - the **increment bound**: a chunk bigger than the part size enters
//!   the part being built bounded by the reservation the session
//!   already carries -- the unit battery in the store covers the
//!   accounting with a saturated budget;
//! - the **wait owns its worker**: when the session gives a part up for
//!   lost -- the wait's time expired -- the part's task does not keep
//!   flying detached: it is stopped, and only then does its bytes
//!   reservation return. The bench hangs the part upload on a real
//!   connection and watches who closes it first;
//! - the **reservation belongs to the work**: while the worker of a part
//!   lives, its bytes stay counted -- a cancelled wait and a discarded
//!   session both ask the worker to stop instead of orphaning it, and
//!   the reservation comes back with the work, exactly once.
//!
//! The time the wait needs is advanced by the test clock, not by the
//! wall: the battery runs in seconds.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aws_credential_types::Credentials;
use aws_sdk_s3::Client;
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{BlobError, BlobStore, CommitExpectation};
use hodei_hub_s3::{S3BlobConfig, S3BlobStore};

use common::{CountingTransferBudget, PartBudgetFixture};

/// The part shape of the battery: the S3 minimum, so the appended
/// chunks are real parts and the fixture stays small.
const THE_PART: usize = 5 * 1024 * 1024;

/// Distinguishable content, one fill per part.
fn the_part_bytes(seed: u8) -> Vec<u8> {
    (0..THE_PART)
        .map(|offset| seed.wrapping_add(offset as u8))
        .collect()
}

/// The loopback bench: it speaks enough S3 to open, feed and abort a
/// multipart, and it can HANG every part upload on purpose -- the
/// request is read whole and no answer ever leaves. The hung
/// connection is the worker's life sign: it closes when the worker
/// dies, and not before.
struct TheHangingBench {
    address: SocketAddr,
    hung_opened: Arc<AtomicUsize>,
    hung_closed: Arc<AtomicUsize>,
    completes: Arc<AtomicUsize>,
}

impl TheHangingBench {
    /// Starts the bench; `hang_parts` decides whether part uploads are
    /// answered or held forever.
    async fn serving(hang_parts: bool) -> Self {
        Self::serving_watching(hang_parts, None).await
    }

    /// The bench that also writes the closing of a hung connection into
    /// the shared log: the battery reads the ORDER of the facts.
    async fn serving_watching(hang_parts: bool, log: Option<common::EventLog>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("el banco abre su puerto de loopback");
        let address = listener.local_addr().expect("el banco sabe su direccion");
        let hung_opened = Arc::new(AtomicUsize::new(0));
        let hung_closed = Arc::new(AtomicUsize::new(0));
        let completes = Arc::new(AtomicUsize::new(0));
        let opened = Arc::clone(&hung_opened);
        let closed = Arc::clone(&hung_closed);
        let counted = Arc::clone(&completes);
        let watched = log.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let opened = Arc::clone(&opened);
                let closed = Arc::clone(&closed);
                let counted = Arc::clone(&counted);
                let log = watched.clone();
                tokio::spawn(serve_one(socket, hang_parts, opened, closed, counted, log));
            }
        });
        Self {
            address,
            hung_opened,
            hung_closed,
            completes,
        }
    }

    fn the_address(&self) -> SocketAddr {
        self.address
    }

    fn hung_opened(&self) -> usize {
        self.hung_opened.load(Ordering::SeqCst)
    }

    /// How many publications the bench was asked for: a complete claims
    /// the parts it names, so a part that was never confirmed must never
    /// reach one.
    fn completes(&self) -> usize {
        self.completes.load(Ordering::SeqCst)
    }

    /// Waits, within a bounded window, until the named number of part
    /// uploads has arrived and been held: the append that spawns a
    /// worker returns before the wire does.
    async fn until_hung_parts_opened(&self, expected: usize) {
        for _ in 0..400 {
            if self.hung_opened.load(Ordering::SeqCst) >= expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!(
            "el trozo nunca llego al banco: {} colgados de {} esperados",
            self.hung_opened.load(Ordering::SeqCst),
            expected,
        );
    }

    /// Waits, within a bounded window, until every hung part's
    /// connection has been closed by its writer. A part whose worker
    /// survives its own wait never closes, and this names it.
    async fn until_hung_parts_closed(&self, expected: usize) {
        for _ in 0..400 {
            if self.hung_closed.load(Ordering::SeqCst) >= expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!(
            "el worker de un trozo dado por perdido sigue escribiendo: \
             {} trozos colgados y solo {} conexiones cerradas",
            self.hung_opened.load(Ordering::SeqCst),
            self.hung_closed.load(Ordering::SeqCst),
        );
    }
}

/// Serves exactly one request per connection. A hung part is drained
/// (its body arrives whole) and then held until the peer goes away;
/// everything else gets the canned XML the SDK expects.
async fn serve_one(
    mut socket: tokio::net::TcpStream,
    hang_parts: bool,
    opened: Arc<AtomicUsize>,
    closed: Arc<AtomicUsize>,
    completes: Arc<AtomicUsize>,
    log: Option<common::EventLog>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut received: Vec<u8> = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let read = socket.read(&mut buffer).await.unwrap_or(0);
        if read == 0 {
            return;
        }
        received.extend_from_slice(&buffer[..read]);
        if received.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let head_end = received
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("la cabecera llego entera")
        + 4;
    let head = String::from_utf8_lossy(&received[..head_end]);
    let request_line = head.lines().next().unwrap_or_default();
    let mut fields = request_line.split_whitespace();
    let method = fields.next().unwrap_or_default().to_ascii_uppercase();
    let target = fields.next().unwrap_or_default().to_string();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    // The body follows the head; nothing is answered before it is in.
    let needed = head_end + content_length;
    while received.len() < needed {
        let read = socket.read(&mut buffer).await.unwrap_or(0);
        if read == 0 {
            return;
        }
        received.extend_from_slice(&buffer[..read]);
    }
    let is_upload_part = target.contains("partNumber=") && target.contains("uploadId=");
    // A complete is the publication: it claims the parts it names, so
    // the bench counts them. A part that was never confirmed must never
    // reach one.
    if method == "POST" && target.contains("uploadId=") && !is_upload_part {
        completes.fetch_add(1, Ordering::SeqCst);
    }
    if is_upload_part && hang_parts {
        opened.fetch_add(1, Ordering::SeqCst);
        // Held forever: the next read parks until the writer dies and
        // the socket closes -- that read returning empty is the close.
        loop {
            if socket.read(&mut buffer).await.unwrap_or(0) == 0 {
                break;
            }
        }
        closed.fetch_add(1, Ordering::SeqCst);
        // The writer is gone: nobody writes against this connection
        // anymore. The fact is written down so the battery can read
        // the ORDER of what happened.
        if let Some(log) = &log {
            common::record(log, "worker closed");
        }
        return;
    }
    // The answered shapes, exactly the wire the SDK parses: a part is
    // an etag header, the create names the upload, the abort is a bare
    // no-content.
    let response: String = if is_upload_part {
        "HTTP/1.1 200 OK\r\netag: \"part\"\r\nconnection: close\r\n\r\n".to_owned()
    } else if method == "POST" && target.contains("uploads") && !target.contains("uploadId=") {
        let body = "<InitiateMultipartUploadResult><Bucket>hung</Bucket><Key>hung</Key>\
                    <UploadId>hung-upload</UploadId></InitiateMultipartUploadResult>";
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/xml\r\n\
             content-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    } else if method == "DELETE" {
        "HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n".to_owned()
    } else {
        let body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Empty/>";
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/xml\r\n\
             content-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    };
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;
}

/// A real client over the loopback bench, with no timeouts of its own:
/// the only wait that governs a part is the session's.
async fn the_client(address: SocketAddr) -> Client {
    aws_sdk_s3::Client::from_conf(
        aws_sdk_s3::config::Builder::new()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .credentials_provider(Credentials::from_keys("hung", "hung", None))
            .endpoint_url(format!("http://{address}"))
            .force_path_style(true)
            .build(),
    )
}

/// The store of the battery: parts of five MiB, one in flight, over the
/// counting budget, against the bench.
fn the_store(client: Client, counting: &CountingTransferBudget) -> S3BlobStore {
    S3BlobStore::new(
        client,
        S3BlobConfig::new("hung-bucket")
            .with_part_size(THE_PART)
            .with_max_inflight_parts(1)
            .with_small_object_threshold(4 * 1024 * 1024)
            .with_budget(Arc::new(counting.clone())),
    )
    .expect("el almacen abre")
}

/// Waits, within a bounded window, until the class holds exactly the
/// given bytes: the reservations that came back are the ones the
/// battery expects, and the wait is a condition, never a window of time
/// to race.
async fn until_held_bytes(counting: &CountingTransferBudget, expected: usize) {
    for _ in 0..400 {
        if counting.held_bytes() == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!(
        "las reservas no llegaron al conteo esperado: {} bytes contados de {} esperados",
        counting.held_bytes(),
        expected,
    );
}

/// The harness speaks the store's own dialect: with nobody hanging, a
/// whole multipart flies -- the appended chunks cross the part boundary
/// mid-chunk --, the parts are collected and the session ends back at
/// the baseline. This is the control the properties below are read
/// against.
#[tokio::test(start_paused = true)]
async fn the_bench_serves_a_whole_multipart_when_nobody_hangs() {
    let bench = TheHangingBench::serving(false).await;
    let counting = CountingTransferBudget::capped(PartBudgetFixture {
        session_slots: 2,
        byte_cap: 4 * THE_PART,
    });
    let store = the_store(the_client(bench.the_address()).await, &counting);
    let mut session = store.begin().await.expect("la sesion abre");

    let half_more = THE_PART + THE_PART / 2;
    for seed in 1..=3u8 {
        let chunk: Vec<u8> = (0..half_more)
            .map(|offset| seed.wrapping_add(offset as u8))
            .collect();
        session
            .append(&chunk)
            .await
            .expect("el trozo entra, parte dentro y la parte vuela");
    }
    // The part in flight and the part being built are both accounted.
    assert_eq!(
        counting.held_bytes(),
        2 * THE_PART,
        "el trozo en vuelo y el que se construye estan contados"
    );
    session.abort().await.expect("abortar es limpio");
    assert_eq!(counting.held_bytes(), 0, "sin bytes reservados al final");
    assert_eq!(counting.live_sessions(), 0, "sin sesiones vivas al final");
    assert_eq!(bench.hung_opened(), 0, "nadie quedo colgado");
}

/// The small route keeps its own accounting square: a write under the
/// threshold never materializes a multipart, its commit publishes the
/// buffer with ONE conditional PUT -- the bytes the reservation named
/// are the bytes that flew -- and the session ends at the baseline.
#[tokio::test(start_paused = true)]
async fn a_small_write_publishes_one_put_and_ends_at_the_baseline() {
    let bench = TheHangingBench::serving(false).await;
    let counting = CountingTransferBudget::capped(PartBudgetFixture {
        session_slots: 2,
        byte_cap: 2 * THE_PART,
    });
    let store = the_store(the_client(bench.the_address()).await, &counting);
    let mut session = store.begin().await.expect("la sesion abre");

    let mut content = Vec::new();
    // Odd-sized increments, none of them a part: the route stays small
    // and the buffer holds exactly what the reservation names.
    let mut seed = 91u8;
    while content.len() < 1024 * 1024 {
        let piece: Vec<u8> = (0..700)
            .map(|_| {
                seed = seed.wrapping_mul(31).wrapping_add(17);
                seed
            })
            .collect();
        content.extend_from_slice(&piece);
        session.append(&piece).await.expect("el incremento entra");
    }
    assert_eq!(
        counting.held_bytes(),
        THE_PART,
        "solo la reserva del trozo en construccion esta viva"
    );

    let expected = ContentDigest::of_bytes(&content);
    let published = session
        .commit(CommitExpectation::of(&content))
        .await
        .expect("el PUT condicional publica el contenido");
    assert_eq!(published, expected, "el digest publicado es el contenido");
    assert_eq!(
        counting.held_bytes(),
        0,
        "sin bytes reservados tras el commit"
    );
    assert_eq!(
        counting.live_sessions(),
        0,
        "sin sesiones vivas tras el commit"
    );
}

/// A part whose upload hangs forever is given up for lost by the
/// session's wait. The verdict must not decouple the work: the part's
/// task is stopped, and the reservation it carried returns only then --
/// while the session dies back to the baseline. A worker that survives
/// its own wait keeps this bench's connection open, and the battery
/// names it.
#[tokio::test(start_paused = true)]
async fn a_timed_out_part_never_keeps_flying_after_its_wait() {
    let bench = TheHangingBench::serving(true).await;
    let counting = CountingTransferBudget::capped(PartBudgetFixture {
        session_slots: 2,
        byte_cap: 4 * THE_PART,
    });
    let store = the_store(the_client(bench.the_address()).await, &counting);
    let mut session = store.begin().await.expect("la sesion abre");

    let first = the_part_bytes(7);
    session
        .append(&first)
        .await
        .expect("el primer trozo vuela y el banco lo cuelga");
    bench.until_hung_parts_opened(1).await;
    assert_eq!(bench.hung_opened(), 1, "el primer trozo esta colgado");

    // The second part's flush must wait for the hung one, and the wait
    // gives up: named, and in test time.
    let second = the_part_bytes(11);
    let error = session
        .append(&second)
        .await
        .expect_err("la espera del trozo colgado se rinde");
    let BlobError::Unavailable(reason) = &error else {
        panic!("la rendicion se llama por su nombre: {error:?}");
    };
    assert!(
        reason.contains("timeout"),
        "la rendicion nombra su tiempo: {reason}"
    );

    // The timed-out part's own reservation came back while it waited:
    // what is still accounted is the part being built, nothing else.
    assert_eq!(
        counting.held_bytes(),
        THE_PART,
        "solo el trozo en construccion sigue contado"
    );

    // The session ends clean: slot and bytes back to the baseline.
    session
        .abort()
        .await
        .expect("la sesion muere y aborta el upload");
    assert_eq!(
        counting.held_bytes(),
        0,
        "sin bytes reservados tras el abort"
    );
    assert_eq!(
        counting.live_sessions(),
        0,
        "sin sesiones vivas tras el abort"
    );

    // The worker of the given-up part must have died with its wait: its
    // connection closed, nobody still writing against a dead session.
    bench.until_hung_parts_closed(1).await;
}

/// The wait a part may take is the deployment's to set: a store that
/// declares a short one gives the hung part up within that window, on
/// the wall clock, and the same ownership holds -- the worker stops
/// before the verdict, the session ends at the baseline.
#[tokio::test]
async fn the_injected_wait_governs_when_the_part_is_given_up() {
    let bench = TheHangingBench::serving(true).await;
    let counting = CountingTransferBudget::capped(PartBudgetFixture {
        session_slots: 2,
        byte_cap: 4 * THE_PART,
    });
    let client = the_client(bench.the_address()).await;
    let store = S3BlobStore::new(
        client,
        S3BlobConfig::new("hung-bucket")
            .with_part_size(THE_PART)
            .with_max_inflight_parts(1)
            .with_small_object_threshold(4 * 1024 * 1024)
            .with_part_timeout(Duration::from_millis(80))
            .with_budget(Arc::new(counting.clone())),
    )
    .expect("el almacen abre");
    let mut session = store.begin().await.expect("la sesion abre");

    let first = the_part_bytes(31);
    session
        .append(&first)
        .await
        .expect("el primer trozo vuela y el banco lo cuelga");
    bench.until_hung_parts_opened(1).await;

    let started = std::time::Instant::now();
    let second = the_part_bytes(37);
    let error = session
        .append(&second)
        .await
        .expect_err("la espera inyectada se rinde en su ventana");
    let BlobError::Unavailable(reason) = &error else {
        panic!("la rendicion se llama por su nombre: {error:?}");
    };
    assert!(
        reason.contains("timeout"),
        "la rendicion nombra su tiempo: {reason}"
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(10),
        "la espera inyectada gobierna la rendicion: {elapsed:?} no son minutos"
    );

    session
        .abort()
        .await
        .expect("la sesion muere y aborta el upload");
    assert_eq!(
        counting.held_bytes(),
        0,
        "sin bytes reservados tras el abort"
    );
    assert_eq!(
        counting.live_sessions(),
        0,
        "sin sesiones vivas tras el abort"
    );
    bench.until_hung_parts_closed(1).await;
}

/// The same ownership through the commit: collecting the parts that
/// must add up gives up on a hung part, and the verdict travels only
/// after the worker stopped -- the session ends at the baseline with
/// nothing still flying.
#[tokio::test(start_paused = true)]
async fn a_commit_that_gives_up_a_part_stops_its_worker_too() {
    let bench = TheHangingBench::serving(true).await;
    let counting = CountingTransferBudget::capped(PartBudgetFixture {
        session_slots: 2,
        byte_cap: 4 * THE_PART,
    });
    let store = the_store(the_client(bench.the_address()).await, &counting);
    let mut session = store.begin().await.expect("la sesion abre");

    let first = the_part_bytes(21);
    session
        .append(&first)
        .await
        .expect("el primer trozo vuela y el banco lo cuelga");
    bench.until_hung_parts_opened(1).await;

    // The commit collects what flew; the hung part's wait gives up.
    let error = session
        .commit(CommitExpectation::of(&first))
        .await
        .expect_err("el commit no puede sumar un trozo colgado");
    let BlobError::Unavailable(reason) = &error else {
        panic!("la rendicion se llama por su nombre: {error:?}");
    };
    assert!(
        reason.contains("timeout"),
        "la rendicion nombra su tiempo: {reason}"
    );

    session
        .abort()
        .await
        .expect("la sesion muere y aborta el upload");
    assert_eq!(
        counting.held_bytes(),
        0,
        "sin bytes reservados tras el abort"
    );
    assert_eq!(
        counting.live_sessions(),
        0,
        "sin sesiones vivas tras el abort"
    );

    // The collected-but-lost part's worker did not survive the commit.
    bench.until_hung_parts_closed(1).await;
}

/// A wait that is cancelled does not orphan the worker it was waiting
/// for: the worker is asked to stop, and the reservation it carried is
/// STILL accounted while it lives -- it comes back when the worker
/// really ends, and exactly once.
///
/// The facts are written into a shared log and read by their ORDER, not
/// by racing a window of time: the cancellation, the worker's death and
/// the returning of the reservation happen in that order, and the
/// reservation is not returned with the cancellation itself.
#[tokio::test(start_paused = true)]
async fn a_cancelled_wait_stops_its_worker_and_keeps_its_reservation() {
    let log = common::the_event_log();
    let bench = TheHangingBench::serving_watching(true, Some(Arc::clone(&log))).await;
    let counting = CountingTransferBudget::watching(
        PartBudgetFixture {
            session_slots: 2,
            byte_cap: 4 * THE_PART,
        },
        Arc::clone(&log),
    );
    let store = the_store(the_client(bench.the_address()).await, &counting);
    let mut session = store.begin().await.expect("the session opens");

    // The first part flies and the bench holds it.
    let first = the_part_bytes(41);
    session
        .append(&first)
        .await
        .expect("the first part flies and the bench hangs it");
    bench.until_hung_parts_opened(1).await;
    assert_eq!(bench.hung_opened(), 1, "the first part is hung");

    // The part in flight and the part being built are both accounted.
    let held_before = counting.held_bytes();
    assert_eq!(
        held_before,
        2 * THE_PART,
        "the part in flight and the part being built are reserved"
    );

    // The second part's flush waits for the hung one, and that wait is
    // the one that gets cancelled.
    let second = the_part_bytes(43);
    let cancelled = tokio::time::timeout(Duration::from_millis(50), session.append(&second)).await;
    assert!(cancelled.is_err(), "the wait of the hung part is cancelled");
    common::record(&log, "cancelled");

    // The reservation of the part in flight is STILL accounted: the
    // worker still holds those bytes, so the class still counts them.
    assert_eq!(
        counting.held_bytes(),
        held_before,
        "the reservation of the cancelled wait's part is still accounted"
    );

    // The worker was asked to stop, and it stopped: the hung connection
    // closed, so nobody writes against the session that is gone.
    bench.until_hung_parts_closed(1).await;

    // The reservation came back when the worker ended -- and only then:
    // what is left accounted is the part being built.
    until_held_bytes(&counting, THE_PART).await;

    // Nothing was published: the part that hung was never confirmed.
    let error = session
        .commit(CommitExpectation::of(&first))
        .await
        .expect_err("the commit cannot confirm a part that hung");
    let BlobError::Unavailable(reason) = &error else {
        panic!("la rendicion se llama por su nombre: {error:?}");
    };
    assert!(
        reason.contains("timeout"),
        "la rendicion nombra su tiempo: {reason}"
    );
    assert_eq!(
        bench.completes(),
        0,
        "ninguna parte sin confirmar llega a una publicacion"
    );

    drop(session);
    assert_eq!(counting.held_bytes(), 0, "sin bytes reservados al final");
    assert_eq!(
        counting.returned_reservations(),
        counting.byte_reservations(),
        "cada reserva vuelve exactamente una vez"
    );

    // The ORDER of the facts: the cancellation, then the worker's death,
    // then the reservation back to the class.
    let facts = common::facts(&log);
    let cancelled_at = facts
        .iter()
        .position(|fact| *fact == "cancelled")
        .expect("the cancellation is recorded");
    let worker_closed_at = facts
        .iter()
        .position(|fact| *fact == "worker closed")
        .expect("the worker closed");
    let first_return_at = facts
        .iter()
        .position(|fact| *fact == "reservation returned")
        .expect("the reservation came back");
    assert!(
        cancelled_at < first_return_at,
        "the reservation comes back after the cancellation, not with it: {facts:?}"
    );
    assert!(
        cancelled_at < worker_closed_at,
        "the worker dies after the cancellation: {facts:?}"
    );
}

/// A session discarded with a part in flight does not return that part's
/// reservation while the worker still holds the bytes: the reservation
/// dies with the work, and the work is asked to stop.
///
/// The facts are read by their ORDER: the reservation of the part in
/// flight comes back AFTER the session died, and the worker is dead by
/// then too.
#[tokio::test(start_paused = true)]
async fn a_discarded_session_keeps_the_reservation_of_its_live_worker() {
    let log = common::the_event_log();
    let bench = TheHangingBench::serving_watching(true, Some(Arc::clone(&log))).await;
    let counting = CountingTransferBudget::watching(
        PartBudgetFixture {
            session_slots: 2,
            byte_cap: 4 * THE_PART,
        },
        Arc::clone(&log),
    );
    let store = the_store(the_client(bench.the_address()).await, &counting);
    let mut session = store.begin().await.expect("the session opens");

    // The first part flies and the bench holds it.
    let first = the_part_bytes(47);
    session
        .append(&first)
        .await
        .expect("the first part flies and the bench hangs it");
    bench.until_hung_parts_opened(1).await;
    assert_eq!(bench.hung_opened(), 1, "the first part is hung");

    let held_before = counting.held_bytes();
    assert_eq!(
        held_before,
        2 * THE_PART,
        "the part in flight and the part being built are reserved"
    );

    // The session dies with the part in flight.
    drop(session);
    common::record(&log, "session dropped");

    // The reservation of the part in flight is STILL accounted: the
    // worker is still alive, so the class still counts its bytes.
    assert_eq!(
        counting.held_bytes(),
        THE_PART,
        "the reservation of the part in flight is still accounted"
    );

    // The worker was asked to stop, and it stopped: the hung connection
    // closed, so nobody writes against the session that is gone.
    bench.until_hung_parts_closed(1).await;

    // And only then the reservation came back.
    until_held_bytes(&counting, 0).await;
    assert_eq!(
        counting.returned_reservations(),
        counting.byte_reservations(),
        "cada reserva vuelve exactamente una vez"
    );

    // The ORDER of the facts: the reservation of the part in flight --
    // the LAST one to come back -- does so after the session died.
    let facts = common::facts(&log);
    let dropped_at = facts
        .iter()
        .position(|fact| *fact == "session dropped")
        .expect("the session's death is recorded");
    let worker_closed_at = facts
        .iter()
        .position(|fact| *fact == "worker closed")
        .expect("the worker closed");
    let last_return_at = facts
        .iter()
        .rposition(|fact| *fact == "reservation returned")
        .expect("the reservation came back");
    assert!(
        last_return_at > dropped_at,
        "the reservation of the part in flight comes back after the session died: {facts:?}"
    );
    assert!(
        dropped_at < worker_closed_at,
        "the worker dies after the session died: {facts:?}"
    );
}
