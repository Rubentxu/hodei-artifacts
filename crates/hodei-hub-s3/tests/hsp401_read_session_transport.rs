//! The transport double of the native read session (HSP-401, AC1): a
//! minimal S3-shaped HTTP server that **counts** what the session asks of
//! the wire. The production claim is one GET for a whole read and one
//! Range GET for an interval, with a HEAD only where the session says it
//! may spend one; here that claim is counted, against the real SDK, on a
//! logical size big enough (16 MiB) that any per-frame or per-buffer
//! behavior would show.
//!
//! What this double is not: it does not replace the LocalStack benches,
//! and it does not measure the server. It measures **the store's own
//! behavior on the wire**, call by call.

#[allow(dead_code)]
#[path = "common/memory_counter.rs"]
mod memory_counter;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use aws_credential_types::Credentials;
use aws_sdk_s3::Client;
use aws_sdk_s3::config::Region;
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{BlobError, BlobStore, ReadRange, ReadRequest};
use hodei_hub_s3::{S3BackendProfile, S3BlobConfig, S3BlobStore};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// The object the double serves: big enough that a session that collected
/// or re-asked would show in the counters and in the loop.
const THE_SIZE: usize = 16 * 1024 * 1024;
const VIRTUAL_SIZE: u64 = 64 * 1024 * 1024 * 1024;
const VIRTUAL_CHUNK_BYTES: usize = 1024;

/// The distinguishable body of the double's object.
fn the_pattern() -> Vec<u8> {
    (0..THE_SIZE)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(7))
        .collect()
}

/// How far the double's honesty may be bent, one bend per case.
#[derive(Clone, Copy, PartialEq)]
enum Bend {
    /// A straight object store: what is asked is what is served, an
    /// unsatisfiable offset is a 416 and a range past the end is clamped,
    /// exactly as a real S3 serves.
    None,
    /// A range served shorter than asked, but inside the total: the
    /// server's own decision to serve less than the closed range.
    ShortRange,
    /// A content-range whose start is not the asked one.
    WrongStart,
    WrongLength,
    Bare416,
    VirtualRange,
    ExactChunked,
    NoEnd,
    ShortBody,
    ShortStall,
    ExtraChunk,
    IgnoreRange,
}

struct TheDouble {
    endpoint: String,
    gets: Arc<AtomicUsize>,
    heads: Arc<AtomicUsize>,
    source_bytes: Arc<AtomicUsize>,
    source_stopped: Arc<AtomicBool>,
}

impl TheDouble {
    /// The double listening on its own port, with its own counters.
    async fn serving(body: Arc<Vec<u8>>, bend: Bend) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("el doble escucha en el localhost");
        let endpoint = format!("http://{}", listener.local_addr().expect("la direccion"));
        let gets = Arc::new(AtomicUsize::new(0));
        let heads = Arc::new(AtomicUsize::new(0));
        let source_bytes = Arc::new(AtomicUsize::new(0));
        let source_stopped = Arc::new(AtomicBool::new(false));
        let loop_source_stopped = Arc::clone(&source_stopped);
        let loop_source_bytes = Arc::clone(&source_bytes);
        let loop_body = Arc::clone(&body);
        let loop_gets = Arc::clone(&gets);
        let loop_heads = Arc::clone(&heads);
        let loop_bend = Arc::new(Mutex::new(bend));
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                serve(
                    stream,
                    &loop_body,
                    &loop_gets,
                    &loop_heads,
                    &loop_bend,
                    &loop_source_bytes,
                    &loop_source_stopped,
                )
                .await;
            }
        });
        Self {
            endpoint,
            gets,
            heads,
            source_bytes,
            source_stopped,
        }
    }

    /// The client of the store, pointed at the double with path-style
    /// addressing, exactly as a deployment points at its endpoint.
    async fn a_client(&self) -> Client {
        self.a_client_with_stall_protection(true).await
    }

    async fn a_client_with_stall_protection(&self, enabled: bool) -> Client {
        let config = (!enabled).then(aws_sdk_s3::config::StalledStreamProtectionConfig::disabled);
        self.a_client_with_protection(config).await
    }

    async fn a_client_with_protection(
        &self,
        protection: Option<aws_sdk_s3::config::StalledStreamProtectionConfig>,
    ) -> Client {
        let credentials = Credentials::from_keys("test", "test", None);
        let sdk = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .credentials_provider(credentials)
            .load()
            .await;
        let mut builder = aws_sdk_s3::config::Builder::from(&sdk)
            .endpoint_url(&self.endpoint)
            .force_path_style(true);
        if let Some(protection) = protection {
            builder = builder.stalled_stream_protection(protection);
        }
        let s3_config = builder.build();
        Client::from_conf(s3_config)
    }

    async fn a_store(&self) -> S3BlobStore {
        S3BlobStore::new(self.a_client().await, S3BlobConfig::new("hsp401-transport"))
            .expect("el almacen abre")
    }

    fn the_gets(&self) -> usize {
        self.gets.load(Ordering::SeqCst)
    }

    async fn wait_until_source_stops(&self) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !self.source_stopped.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the source observes cancellation");
    }

    fn the_heads(&self) -> usize {
        self.heads.load(Ordering::SeqCst)
    }
}

/// One connection of the double: the request head is read, the method and
/// the Range header are recorded, and the answer is written part by part,
/// the way an object store streams a body.
async fn serve(
    mut stream: TcpStream,
    body: &Arc<Vec<u8>>,
    gets: &AtomicUsize,
    heads: &AtomicUsize,
    bend: &Mutex<Bend>,
    source_bytes: &AtomicUsize,
    source_stopped: &AtomicBool,
) {
    let mut head = Vec::new();
    let mut buffer = [0u8; 4096];
    // The head ends at the first empty line; the body of a GET is empty,
    // so nothing of interest follows it.
    loop {
        let read = match stream.read(&mut buffer).await {
            Ok(0) => return,
            Ok(read) => read,
            Err(_) => return,
        };
        head.extend_from_slice(&buffer[..read]);
        if head.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if head.len() > 64 * 1024 {
            return;
        }
    }
    let head = String::from_utf8_lossy(&head);
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default().to_string();
    let range = lines.take_while(|line| !line.is_empty()).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("range")
            .then(|| value.trim().to_string())
    });

    if request_line.starts_with("HEAD") {
        heads.fetch_add(1, Ordering::SeqCst);
        let answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(answer.as_bytes()).await;
        let _ = stream.shutdown().await;
        return;
    }
    if !request_line.starts_with("GET") {
        let _ = stream
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        let _ = stream.shutdown().await;
        return;
    }
    gets.fetch_add(1, Ordering::SeqCst);

    // Copied out of the lock: the guard must not cross an await.
    let bend_now = *bend.lock().expect("la torcedura no esta envenenada");
    match (bend_now, range.as_deref()) {
        (Bend::ShortStall, None) => {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            if stream.write_all(head.as_bytes()).await.is_err()
                || stream.write_all(&body[..1023]).await.is_err()
            {
                return;
            }
            source_bytes.fetch_add(1023, Ordering::SeqCst);
            let mut buffer = [0; 1];
            let _ = stream.read(&mut buffer).await;
            source_stopped.store(true, Ordering::SeqCst);
        }
        (_, None) => {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream_the_body(&mut stream, head, body, source_bytes).await;
        }
        (Bend::VirtualRange, Some(asked)) => {
            let Some((start, end)) = the_range_bounds_of(asked) else {
                return;
            };
            if end < start || end - start + 1 > VIRTUAL_CHUNK_BYTES || end as u64 >= VIRTUAL_SIZE {
                return;
            }
            let mut chunk = [0u8; VIRTUAL_CHUNK_BYTES];
            let length = end - start + 1;
            for (index, byte) in chunk[..length].iter_mut().enumerate() {
                *byte = ((start + index) as u8).wrapping_mul(31).wrapping_add(7);
            }
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{VIRTUAL_SIZE}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
            );
            stream_the_body(&mut stream, head, &chunk[..length], source_bytes).await;
        }
        (Bend::Bare416, Some(_)) => {
            let _ = stream.write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            let _ = stream.shutdown().await;
        }
        (Bend::IgnoreRange, Some(_)) => {
            source_stopped.store(false, Ordering::SeqCst);
            let head =
                "HTTP/1.1 200 OK\r\nContent-Length: 68719476736\r\nConnection: close\r\n\r\n";
            if stream.write_all(head.as_bytes()).await.is_err() {
                source_stopped.store(true, Ordering::SeqCst);
                return;
            }
            let chunk = [7u8; 64 * 1024];
            loop {
                if write_payload(&mut stream, &chunk, source_bytes)
                    .await
                    .is_err()
                {
                    source_stopped.store(true, Ordering::SeqCst);
                    return;
                }
            }
        }
        (Bend::ShortBody | Bend::ShortStall, Some(asked)) => {
            let Some((start, end)) = the_range_bounds_of(asked) else {
                return;
            };
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
                body.len(),
                end - start
            );
            if stream.write_all(head.as_bytes()).await.is_err()
                || stream.write_all(&body[start..end]).await.is_err()
                || stream.write_all(b"\r\n").await.is_err()
            {
                return;
            }
            source_bytes.fetch_add(end - start, Ordering::SeqCst);
            if bend_now == Bend::ShortBody {
                let _ = stream.write_all(b"0\r\n\r\n").await;
                return;
            }
            let mut buffer = [0; 1];
            let _ = stream.read(&mut buffer).await;
            source_stopped.store(true, Ordering::SeqCst);
        }
        (Bend::ExactChunked | Bend::ExtraChunk | Bend::NoEnd, Some(asked)) => {
            let Some((start, end)) = the_range_bounds_of(asked) else {
                return;
            };
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
                body.len(),
                end - start + 1
            );
            if stream.write_all(head.as_bytes()).await.is_err()
                || stream.write_all(&body[start..=end]).await.is_err()
                || stream.write_all(b"\r\n").await.is_err()
            {
                return;
            }
            source_bytes.fetch_add(end - start + 1, Ordering::SeqCst);
            if bend_now == Bend::NoEnd {
                let mut buffer = [0; 1];
                let _ = stream.read(&mut buffer).await;
                source_stopped.store(true, Ordering::SeqCst);
                return;
            }
            if bend_now == Bend::ExactChunked {
                let _ = stream.write_all(b"0\r\n\r\n").await;
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if stream.write_all(b"1\r\nx\r\n").await.is_err() {
                source_stopped.store(true, Ordering::SeqCst);
                return;
            }
            source_bytes.fetch_add(1, Ordering::SeqCst);
            let extra = [b'x'; 64 * 1024];
            loop {
                if stream.write_all(b"10000\r\n").await.is_err()
                    || stream.write_all(&extra).await.is_err()
                    || stream.write_all(b"\r\n").await.is_err()
                {
                    source_stopped.store(true, Ordering::SeqCst);
                    return;
                }
                source_bytes.fetch_add(extra.len(), Ordering::SeqCst);
            }
        }
        (Bend::None, Some(asked)) => {
            // The straight serve, with the bounds a real S3 serves: an
            // offset past the end is a 416, a range that overruns the end
            // is clamped to the end.
            let Some((start, end)) = the_range_bounds_of(asked) else {
                return;
            };
            if start >= body.len() {
                let answer = "HTTP/1.1 416 Requested Range Not Satisfiable\r\n\
                    Content-Type: application/xml\r\nConnection: close\r\n\r\n\
                    <Error><Code>InvalidRange</Code><Message>The requested range is not satisfiable</Message></Error>";
                let _ = stream.write_all(answer.as_bytes()).await;
                let _ = stream.shutdown().await;
                return;
            }
            let end = end.min(body.len() - 1);
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len(),
                end - start + 1
            );
            stream_the_body(&mut stream, head, &body[start..=end], source_bytes).await;
        }
        (Bend::ShortRange, Some(asked)) => {
            // Two bytes of the asked interval: a shorter serve, declared
            // honestly in the content-range.
            let Some((start, _end)) = the_range_bounds_of(asked) else {
                return;
            };
            let served_end = start + 1;
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{served_end}/{}\r\n\
                 Content-Length: 2\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream_the_body(&mut stream, head, &body[start..=served_end], source_bytes).await;
        }
        (Bend::WrongLength, Some(asked)) => {
            let Some((start, end)) = the_range_bounds_of(asked) else {
                return;
            };
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream_the_body(&mut stream, head, &body[start..start + 2], source_bytes).await;
        }
        (Bend::WrongStart, Some(asked)) => {
            // The asked length, at the wrong offset: the content-range
            // names a range the caller did not ask for.
            let Some((start, end)) = the_range_bounds_of(asked) else {
                return;
            };
            let wrong_start = start + 1;
            let wrong_end = end + 1;
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {wrong_start}-{wrong_end}/{}\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len(),
                wrong_end - wrong_start + 1
            );
            stream_the_body(
                &mut stream,
                head,
                &body[wrong_start..=wrong_end],
                source_bytes,
            )
            .await;
        }
    }
}

async fn write_payload(
    stream: &mut TcpStream,
    mut payload: &[u8],
    source_bytes: &AtomicUsize,
) -> std::io::Result<()> {
    while !payload.is_empty() {
        let written = stream.write(payload).await?;
        if written == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        source_bytes.fetch_add(written, Ordering::SeqCst);
        payload = &payload[written..];
    }
    Ok(())
}

/// The answer's head and its body, the body in bounded parts, the way a
/// real server streams it.
async fn stream_the_body(
    stream: &mut TcpStream,
    head: String,
    slice: &[u8],
    source_bytes: &AtomicUsize,
) {
    let _ = stream.write_all(head.as_bytes()).await;
    for part in slice.chunks(256 * 1024) {
        if write_payload(stream, part, source_bytes).await.is_err() {
            return;
        }
    }
    let _ = stream.shutdown().await;
}

/// The `bytes=start-end` of a Range header, as the two bounds.
fn the_range_bounds_of(header: &str) -> Option<(usize, usize)> {
    let rest = header.strip_prefix("bytes=")?;
    let (start, end) = rest.split_once('-')?;
    Some((start.trim().parse().ok()?, end.trim().parse().ok()?))
}

/// AC1: a whole read of a 16 MiB object is **one** GET and no HEAD, and
/// the bytes come out in parts that add up to exactly the object.
#[tokio::test]
async fn a_whole_read_is_one_get_and_no_head() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::None).await;
    let store = double.a_store().await;
    let digest = ContentDigest::of_bytes(&body);

    let mut session = store
        .open_read(&digest, ReadRequest::default())
        .await
        .expect("la sesion entera abre");
    let mut hasher = Sha256::new();
    let mut asks = 0usize;
    while let Some(chunk) = session.next_chunk().await.expect("el trozo sale") {
        hasher.update(&chunk);
        asks += 1;
    }
    assert_eq!(
        ContentDigest::sha256(hex_of(&hasher.finalize())),
        digest,
        "los trozos, en orden, son el objeto entero"
    );
    assert_eq!(session.bytes_read(), THE_SIZE as u64);
    // Few buffers, big logical size: the session asked in bounded parts,
    // not in one giant collect.
    assert!(
        asks > 1,
        "el objeto sale en partes acotadas, no en una sola pieza: {asks}"
    );
    assert_eq!(double.the_gets(), 1, "una lectura entera, un GET");
    assert_eq!(double.the_heads(), 0, "una lectura entera no mira antes");
}

/// AC1: a range read is **one** Range GET with the asked bounds, and no
/// HEAD.
#[tokio::test]
async fn a_range_read_is_one_range_get_and_no_head() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::None).await;
    let store = double.a_store().await;
    let digest = ContentDigest::of_bytes(&body);

    let mut session = store
        .open_read(&digest, ReadRequest::the_range(4096, 1024))
        .await
        .expect("la sesion de tramo abre");
    let mut drained = Vec::new();
    while let Some(chunk) = session.next_chunk().await.expect("el trozo sale") {
        drained.extend_from_slice(&chunk);
    }
    assert_eq!(drained, body[4096..5120], "exactamente el tramo pedido");
    assert_eq!(double.the_gets(), 1, "un tramo, un Range GET");
    assert_eq!(double.the_heads(), 0, "un tramo no mira antes");
}

#[tokio::test]
async fn buffered_range_uses_only_the_requested_interval() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::None).await;
    let store = double.a_store().await;
    let digest = ContentDigest::of_bytes(&body);
    let window = store.read_range(&digest, 4096, 1024).await.unwrap();
    assert_eq!(window, body[4096..5120]);
    assert_eq!(double.the_gets(), 1);
    assert_eq!(double.the_heads(), 0);
    let counts = store.the_read_route_snapshot();
    assert_eq!(counts.range_gets, 1);
    assert_eq!(counts.bytes_served, 1024);
    assert_eq!(double.source_bytes.load(Ordering::SeqCst), 1024);
    assert!(window.capacity() < 2048);
}

#[tokio::test]
async fn virtual_large_object_range_counts_source_and_output_buffers() {
    let body = Arc::new(Vec::new());
    let double = TheDouble::serving(Arc::clone(&body), Bend::VirtualRange).await;
    let store = double.a_store().await;
    let digest = ContentDigest::of_bytes(b"transport-only");
    let offset = 1u64 << 30;
    let expected: Vec<u8> = (0..VIRTUAL_CHUNK_BYTES)
        .map(|i| {
            ((offset as usize + i) as u8)
                .wrapping_mul(31)
                .wrapping_add(7)
        })
        .collect();
    let window = store
        .read_range(&digest, offset, VIRTUAL_CHUNK_BYTES as u64)
        .await
        .unwrap();
    assert_eq!(window, expected);
    assert!(window.capacity() <= VIRTUAL_CHUNK_BYTES * 2);
    let mut session = store
        .open_read(
            &digest,
            ReadRequest {
                range: Some(ReadRange {
                    offset,
                    length: VIRTUAL_CHUNK_BYTES as u64,
                }),
                expected_length: Some(VIRTUAL_SIZE),
            },
        )
        .await
        .unwrap();
    assert_eq!(session.the_info().total_length, VIRTUAL_SIZE);
    let mut delivered = 0;
    let mut peak_chunk = 0;
    while let Some(chunk) = session.next_chunk().await.unwrap() {
        assert_eq!(&chunk[..], &expected[delivered..delivered + chunk.len()]);
        peak_chunk = peak_chunk.max(chunk.len());
        delivered += chunk.len();
    }
    assert_eq!(delivered, VIRTUAL_CHUNK_BYTES);
    assert!(peak_chunk <= VIRTUAL_CHUNK_BYTES);
    assert_eq!(
        double.source_bytes.load(Ordering::SeqCst),
        VIRTUAL_CHUNK_BYTES * 2
    );
    assert_eq!(double.the_gets(), 2);
    assert_eq!(double.the_heads(), 0);
    let counts = store.the_read_route_snapshot();
    assert_eq!(counts.range_gets, 2);
    assert_eq!(counts.gets, 0);
    assert_eq!(counts.heads, 0);
    assert_eq!(counts.bytes_served, (VIRTUAL_CHUNK_BYTES * 2) as u64);
    println!(
        "range source_bytes={} output_capacity={} peak_chunk={} source_buffer={} gets={} heads={}",
        double.source_bytes.load(Ordering::SeqCst),
        window.capacity(),
        peak_chunk,
        VIRTUAL_CHUNK_BYTES,
        double.the_gets(),
        double.the_heads()
    );
}

#[tokio::test]
async fn range_allocation_peak_is_bounded_in_an_isolated_client() {
    const ENDPOINT_ENV: &str = "RANGE_ALLOCATION_TEST_ENDPOINT";
    const CLIENT_PEAK_LIMIT: usize = 8 * 1024 * 1024;
    const CONTROL_RESERVATION: usize = 32 * 1024 * 1024;
    if let Ok(endpoint) = std::env::var(ENDPOINT_ENV) {
        let double = TheDouble {
            endpoint,
            gets: Arc::new(AtomicUsize::new(0)),
            heads: Arc::new(AtomicUsize::new(0)),
            source_bytes: Arc::new(AtomicUsize::new(0)),
            source_stopped: Arc::new(AtomicBool::new(false)),
        };
        let store = double.a_store().await;
        let digest = ContentDigest::of_bytes(b"transport-only");
        memory_counter::begin();
        let control = Vec::<u8>::with_capacity(CONTROL_RESERVATION);
        std::hint::black_box(&control);
        drop(control);
        let control_peak = memory_counter::the_peak_extra();
        assert!(control_peak >= CONTROL_RESERVATION);
        memory_counter::begin();
        let window = store
            .read_range(&digest, 1u64 << 30, VIRTUAL_CHUNK_BYTES as u64)
            .await
            .unwrap();
        let client_peak = memory_counter::the_peak_extra();
        assert_eq!(window.len(), VIRTUAL_CHUNK_BYTES);
        assert!(
            client_peak < CLIENT_PEAK_LIMIT,
            "client allocation peak was {client_peak} bytes"
        );
        println!(
            "client_peak={client_peak} control_peak={control_peak} client_limit={CLIENT_PEAK_LIMIT}"
        );
        return;
    }
    let double = TheDouble::serving(Arc::new(Vec::new()), Bend::VirtualRange).await;
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "range_allocation_peak_is_bounded_in_an_isolated_client",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ENDPOINT_ENV, &double.endpoint)
        .kill_on_drop(true);
    let grace = aws_sdk_s3::config::StalledStreamProtectionConfig::enabled()
        .build()
        .grace_period();
    let result = tokio::time::timeout(grace + std::time::Duration::from_secs(5), command.output())
        .await
        .expect("isolated client exceeded its time budget")
        .unwrap();
    assert!(
        result.status.success(),
        "client failed: stdout={} stderr={}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    print!("{}", String::from_utf8_lossy(&result.stdout));
    assert_eq!(double.the_gets(), 1);
    assert_eq!(double.the_heads(), 0);
    assert_eq!(
        double.source_bytes.load(Ordering::SeqCst),
        VIRTUAL_CHUNK_BYTES
    );
}

#[tokio::test]
async fn ignored_range_is_refused_by_both_read_paths() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::IgnoreRange).await;
    let store = double.a_store().await;
    let digest = ContentDigest::of_bytes(&body);
    assert!(matches!(
        store.read_range(&digest, 4096, 1024).await,
        Err(BlobError::Unavailable(_))
    ));
    assert!(matches!(
        store
            .open_read(&digest, ReadRequest::the_range(4096, 1024))
            .await,
        Err(BlobError::Unavailable(_))
    ));
    let counts = store.the_read_route_snapshot();
    assert_eq!(counts.range_gets, 2);
    assert_eq!(counts.bytes_served, 0);
    double.wait_until_source_stops().await;
    assert!(double.source_bytes.load(Ordering::SeqCst) < THE_SIZE);
    assert_eq!(double.the_gets(), 2);
    assert_eq!(double.the_heads(), 0);
    println!(
        "ignored source_bytes={} served_bytes={} gets={} heads={}",
        double.source_bytes.load(Ordering::SeqCst),
        counts.bytes_served,
        double.the_gets(),
        double.the_heads()
    );
}

#[tokio::test]
async fn range_response_is_checked_for_each_backend_version() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::None).await;
    let digest = ContentDigest::of_bytes(&body);
    for version in [None, Some("unrecognized-version".to_string())] {
        let config = S3BlobConfig::new("range-test")
            .with_profile(S3BackendProfile::Garage)
            .with_backend_version(version);
        let store = S3BlobStore::new(double.a_client().await, config).unwrap();
        assert_eq!(
            store.read_range(&digest, 10, 5).await.unwrap(),
            body[10..15]
        );
        let error = match store
            .open_read(
                &digest,
                ReadRequest {
                    range: Some(ReadRange {
                        offset: 10,
                        length: 5,
                    }),
                    expected_length: Some(THE_SIZE as u64 - 1),
                },
            )
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("a wrong total must be refused"),
        };
        assert_eq!(
            error,
            BlobError::LengthMismatch {
                expected: THE_SIZE as u64 - 1,
                found: THE_SIZE as u64
            }
        );
    }
}

#[tokio::test]
async fn incorrect_partial_content_length_is_refused_before_delivery() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::WrongLength).await;
    let store = double.a_store().await;
    let digest = ContentDigest::of_bytes(&body);
    assert_eq!(
        store.read_range(&digest, 10, 5).await.unwrap_err(),
        BlobError::LengthMismatch {
            expected: 5,
            found: 2
        }
    );
    let result = store
        .open_read(&digest, ReadRequest::the_range(10, 5))
        .await;
    assert!(matches!(
        result,
        Err(BlobError::LengthMismatch {
            expected: 5,
            found: 2
        })
    ));
    assert_eq!(store.the_read_route_snapshot().bytes_served, 0);
}

#[tokio::test]
async fn extra_chunk_after_the_range_is_rejected_without_draining_the_origin() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::ExtraChunk).await;
    let store = double.a_store().await;
    let digest = ContentDigest::of_bytes(&body);
    let error = store.read_range(&digest, 4096, 1024).await.unwrap_err();
    assert!(matches!(error, BlobError::LengthMismatch { expected: 1024, found } if found > 1024));
    assert_eq!(double.the_gets(), 1);
    assert_eq!(double.the_heads(), 0);
    double.wait_until_source_stops().await;
    assert!(double.source_bytes.load(Ordering::SeqCst) < THE_SIZE);
    let counts = store.the_read_route_snapshot();
    assert_eq!(counts.range_gets, 1);
    assert_eq!(counts.integrity_failures, 1);
}

#[tokio::test]
async fn exact_chunked_range_is_accepted_at_body_end() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::ExactChunked).await;
    let store = double.a_store().await;
    let digest = ContentDigest::of_bytes(&body);
    assert_eq!(
        store.read_range(&digest, 4096, 1024).await.unwrap(),
        body[4096..5120]
    );
    assert_eq!(double.source_bytes.load(Ordering::SeqCst), 1024);
    assert_eq!(double.the_gets(), 1);
    assert_eq!(double.the_heads(), 0);
}

#[tokio::test]
async fn session_refuses_extra_chunk_after_the_range() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::ExtraChunk).await;
    let store = double.a_store().await;
    let digest = ContentDigest::of_bytes(&body);
    let mut session = store
        .open_read(&digest, ReadRequest::the_range(4096, 1024))
        .await
        .unwrap();
    let mut delivered = 0;
    let error = loop {
        match session.next_chunk().await {
            Ok(Some(chunk)) => delivered += chunk.len(),
            Err(error) => break error,
            Ok(None) => panic!("the extra chunk must not be accepted"),
        }
    };
    assert!(matches!(error, BlobError::LengthMismatch { expected: 1024, found } if found > 1024));
    assert!(delivered < 1024);
    double.wait_until_source_stops().await;
    assert!(double.source_bytes.load(Ordering::SeqCst) < THE_SIZE);
    assert_eq!(double.the_gets(), 1);
    assert_eq!(double.the_heads(), 0);
}

#[tokio::test]
async fn missing_body_end_is_bounded_even_without_sdk_stall_protection() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::NoEnd).await;
    let client = double.a_client_with_stall_protection(false).await;
    assert!(
        !client
            .config()
            .stalled_stream_protection()
            .unwrap()
            .download_enabled()
    );
    let store = S3BlobStore::new(client, S3BlobConfig::new("range-test")).unwrap();
    let digest = ContentDigest::of_bytes(&body);
    let handle = tokio::spawn(async move { store.read_range(&digest, 4096, 1024).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while double.source_bytes.load(Ordering::SeqCst) != 1024 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the source sends the requested bytes");
    let grace = aws_sdk_s3::config::StalledStreamProtectionConfig::enabled()
        .build()
        .grace_period();
    let error = tokio::time::timeout(grace + std::time::Duration::from_secs(5), handle)
        .await
        .expect("the read must not wait forever for the end of the body")
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&error, BlobError::Unavailable(message) if message.contains("response body stalled beyond the grace period"))
    );
    assert_eq!(double.the_gets(), 1);
    assert_eq!(double.the_heads(), 0);
    assert_eq!(double.source_bytes.load(Ordering::SeqCst), 1024);
    double.wait_until_source_stops().await;
}

#[tokio::test]
async fn stalled_partial_range_is_bounded_without_sdk_stall_protection() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::ShortStall).await;
    let client = double.a_client_with_stall_protection(false).await;
    let store = S3BlobStore::new(client, S3BlobConfig::new("range-test")).unwrap();
    let digest = ContentDigest::of_bytes(&body);
    let grace = aws_sdk_s3::config::StalledStreamProtectionConfig::enabled()
        .build()
        .grace_period();
    let error = tokio::time::timeout(
        grace + std::time::Duration::from_secs(5),
        store.read_range(&digest, 4096, 1024),
    )
    .await
    .expect("a partial stalled response must not block indefinitely")
    .unwrap_err();
    assert!(matches!(error, BlobError::Unavailable(_)));
    double.wait_until_source_stops().await;
    assert_eq!(double.source_bytes.load(Ordering::SeqCst), 1023);
    assert_eq!(double.the_gets(), 1);
    assert_eq!(double.the_heads(), 0);
}

#[tokio::test]
async fn range_uses_client_configured_grace_period() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::ShortStall).await;
    let grace = std::time::Duration::from_millis(300);
    let protection = aws_sdk_s3::config::StalledStreamProtectionConfig::enabled()
        .is_enabled(false)
        .grace_period(grace)
        .build();
    let client = double.a_client_with_protection(Some(protection)).await;
    let store = S3BlobStore::new(client, S3BlobConfig::new("range-test")).unwrap();
    let digest = ContentDigest::of_bytes(&body);
    let start = tokio::time::Instant::now();
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        store.read_range(&digest, 4096, 1024),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(matches!(error, BlobError::Unavailable(_)));
    assert!(start.elapsed() >= grace);
    double.wait_until_source_stops().await;
}

#[tokio::test]
async fn whole_read_is_not_subject_to_range_stall_limit() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::ShortStall).await;
    let grace = std::time::Duration::from_millis(300);
    let protection = aws_sdk_s3::config::StalledStreamProtectionConfig::enabled()
        .is_enabled(false)
        .grace_period(grace)
        .build();
    let client = double.a_client_with_protection(Some(protection)).await;
    let store = S3BlobStore::new(client, S3BlobConfig::new("range-test")).unwrap();
    let digest = ContentDigest::of_bytes(&body);
    let mut session = store
        .open_read(&digest, ReadRequest::default())
        .await
        .unwrap();
    let mut received = 0;
    while received < 1023 {
        received += session.next_chunk().await.unwrap().unwrap().len();
    }
    assert_eq!(received, 1023);
    assert!(
        tokio::time::timeout(grace * 2, session.next_chunk())
            .await
            .is_err()
    );
    session.close().await.unwrap();
    double.wait_until_source_stops().await;
}

#[tokio::test]
async fn bare_http_416_is_a_length_mismatch_for_both_range_paths() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::Bare416).await;
    let store = double.a_store().await;
    let digest = ContentDigest::of_bytes(&body);
    let expected = BlobError::LengthMismatch {
        expected: 1024,
        found: 0,
    };
    assert_eq!(
        store.read_range(&digest, 4096, 1024).await.unwrap_err(),
        expected
    );
    let error = match store
        .open_read(&digest, ReadRequest::the_range(4096, 1024))
        .await
    {
        Ok(_) => panic!("a 416 must not open a session"),
        Err(error) => error,
    };
    assert_eq!(error, expected);
    assert_eq!(double.the_gets(), 2);
    assert_eq!(double.the_heads(), 0);
    assert_eq!(double.source_bytes.load(Ordering::SeqCst), 0);
    let counts = store.the_read_route_snapshot();
    assert_eq!(counts.range_gets, 2);
    assert_eq!(counts.bytes_served, 0);
    assert_eq!(counts.integrity_failures, 2);
}

#[tokio::test]
async fn dropping_a_stalled_range_request_closes_the_source() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::ShortStall).await;
    let client = double.a_client_with_stall_protection(false).await;
    let store = S3BlobStore::new(client, S3BlobConfig::new("range-test")).unwrap();
    let digest = ContentDigest::of_bytes(&body);
    let request = tokio::spawn(async move { store.read_range(&digest, 4096, 1024).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while double.source_bytes.load(Ordering::SeqCst) != 1023 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("source sent the prefix");
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    double.wait_until_source_stops().await;
    assert_eq!(double.the_gets(), 1);
    assert_eq!(double.the_heads(), 0);
    assert_eq!(double.source_bytes.load(Ordering::SeqCst), 1023);
}

#[tokio::test]
async fn short_206_body_is_a_length_mismatch() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::ShortBody).await;
    let store = double.a_store().await;
    let digest = ContentDigest::of_bytes(&body);
    let error = store.read_range(&digest, 4096, 1024).await.unwrap_err();
    assert_eq!(
        error,
        BlobError::LengthMismatch {
            expected: 1024,
            found: 1023
        }
    );
    let mut session = store
        .open_read(&digest, ReadRequest::the_range(4096, 1024))
        .await
        .unwrap();
    let mut received = 0;
    let session_error = loop {
        match session.next_chunk().await {
            Ok(Some(chunk)) => received += chunk.len(),
            Err(error) => break error,
            Ok(None) => panic!("a short body must not succeed"),
        }
    };
    assert_eq!(session_error, error);
    assert_eq!(received, 1023);
    assert_eq!(double.source_bytes.load(Ordering::SeqCst), 2046);
    assert_eq!(double.the_gets(), 2);
    assert_eq!(double.the_heads(), 0);
    assert_eq!(store.the_read_route_snapshot().integrity_failures, 2);
}

/// The empty interval spends the only HEAD the contract allows, and no
/// GET: there is nothing to fetch.
#[tokio::test]
async fn an_empty_interval_spends_one_head_and_no_get() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::None).await;
    let store = double.a_store().await;
    let digest = ContentDigest::of_bytes(&body);

    let mut session = store
        .open_read(
            &digest,
            ReadRequest {
                range: Some(ReadRange {
                    offset: 3,
                    length: 0,
                }),
                ..ReadRequest::default()
            },
        )
        .await
        .expect("el tramo vacio abre");
    assert!(
        session
            .next_chunk()
            .await
            .expect("nada que servir")
            .is_none()
    );
    assert_eq!(double.the_gets(), 0, "el tramo vacio no trae bytes");
    assert_eq!(double.the_heads(), 1, "el tramo vacio mira una vez");
}

/// AC2: a range served shorter than the asked one, inside the total, does
/// not pass: the response does not declare the asked range, and the
/// session refuses it at open, without a byte.
#[tokio::test]
async fn a_range_served_shorter_than_asked_is_refused_at_open() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::ShortRange).await;
    let store = double.a_store().await;
    let digest = ContentDigest::of_bytes(&body);

    let error = match store
        .open_read(&digest, ReadRequest::the_range(10, 5))
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("un tramo servido corto no abre sesion"),
    };
    assert!(
        matches!(error, BlobError::Unavailable(_)),
        "el content-range que no declara lo pedido se nombra: {error}"
    );
    assert_eq!(double.the_gets(), 1, "el veredicto costo un GET, no dos");
}

/// AC2: a content-range whose start is not the asked one is incoherent,
/// and it is refused at open without a byte.
#[tokio::test]
async fn a_content_range_with_the_wrong_start_is_refused_at_open() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::WrongStart).await;
    let store = double.a_store().await;
    let digest = ContentDigest::of_bytes(&body);

    let error = match store
        .open_read(&digest, ReadRequest::the_range(10, 5))
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("un content-range de otro tramo no abre sesion"),
    };
    assert!(
        matches!(error, BlobError::Unavailable(_)),
        "la incoherencia se nombra: {error}"
    );
}

/// The range that goes past the end is not served truncated: the verdict
/// is `LengthMismatch` with what there was, the same numbers the
/// compatibility `read_range` gives.
#[tokio::test]
async fn a_range_past_the_end_is_refused_with_what_there_was() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::None).await;
    let store = double.a_store().await;
    let digest = ContentDigest::of_bytes(&body);

    // The offset past the end: nothing to serve.
    let error = match store
        .open_read(&digest, ReadRequest::the_range(THE_SIZE as u64 + 1, 1))
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("un offset pasado del final no abre sesion"),
    };
    assert_eq!(
        error,
        BlobError::LengthMismatch {
            expected: 1,
            found: 0
        }
    );
    assert_eq!(
        store
            .read_range(&digest, THE_SIZE as u64 + 1, 1)
            .await
            .unwrap_err(),
        error
    );

    // The range that overruns the end: the server clamps it, and the
    // session says how much there was instead of serving it short.
    let error = match store
        .open_read(&digest, ReadRequest::the_range(THE_SIZE as u64 - 2, 10))
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("un tramo que asoma del final no se abre truncado"),
    };
    assert_eq!(
        error,
        BlobError::LengthMismatch {
            expected: 10,
            found: 2
        }
    );
}

/// The expected length is settled against the source's own declaration,
/// before the first byte: a lie never opens.
#[tokio::test]
async fn a_lying_expected_length_never_opens() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::None).await;
    let store = double.a_store().await;
    let digest = ContentDigest::of_bytes(&body);

    let error = match store
        .open_read(
            &digest,
            ReadRequest {
                expected_length: Some(THE_SIZE as u64 - 1),
                ..ReadRequest::default()
            },
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("una longitud mentirosa no abre sesion"),
    };
    assert_eq!(
        error,
        BlobError::LengthMismatch {
            expected: THE_SIZE as u64 - 1,
            found: THE_SIZE as u64
        },
        "la mentira se nombra con lo que hay"
    );
    // The verdict was taken from the response headers of the one GET:
    // still one, and no byte of the 16 MiB crossed the process.
    assert_eq!(double.the_gets(), 1);
}

/// A session closed in the middle of its interval says `SessionClosed`
/// afterwards: explicit termination, not a half state.
#[tokio::test]
async fn a_session_closed_midstream_says_so_afterwards() {
    let body = Arc::new(the_pattern());
    let double = TheDouble::serving(Arc::clone(&body), Bend::None).await;
    let store = double.a_store().await;
    let digest = ContentDigest::of_bytes(&body);

    let mut session = store
        .open_read(&digest, ReadRequest::default())
        .await
        .expect("la sesion abre");
    let _ = session.next_chunk().await.expect("un trozo sale");
    session.close().await.expect("cerrar es limpio");
    let error = session.next_chunk().await.unwrap_err();
    assert_eq!(error, BlobError::SessionClosed);
}

/// The hexadecimal of the bytes.
fn hex_of(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}
