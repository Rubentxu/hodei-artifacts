//! HSP-405 [LST-03]: the verified read contract, taken **red first**.
//!
//! The strict promise of the platform is: **no byte of client content goes
//! out before the SHA-256 and the length of exactly what is about to be
//! served have been checked**. These tests hold that promise against the
//! routes that serve content today, on the native file store, under a
//! deterministic corruption: a same-size mutation, a truncation and a
//! swapped source, whole reads and `Range` reads, with a native double
//! that counts bytes and operations.
//!
//! What each route answers today, at `6751fb9`, is the photograph this
//! suite takes: the transport answers the corrupted bytes as if they were
//! the asked ones — including over `Range` — and a hash-at-the-end stream
//! delivers every frame before its verdict. The verdict this suite
//! demands ("zero bytes under strict") is therefore **failing here on
//! purpose**: this commit delivers NO fix. It is the hole, named.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use hodei_evidence::ContentDigest;
use hodei_hub::blob::{BlobReadSession, BlobStore, FileBlobStore, ReadRequest};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// One frame of the streaming route: the transport chunk (HSP-401).
const FRAME: u64 = 64 * 1024;

/// The content under test: four frames of a deterministic, distinguishable
/// pattern, so every test knows exactly how many bytes a leak would carry.
fn the_content() -> Vec<u8> {
    (0u8..=255).cycle().take(4 * FRAME as usize).collect()
}

/// The native store over its own temporal directory. The tests corrupt
/// the file **behind** the store, the way a disk rot, a tiering mistake
/// or a concurrent rename would.
async fn a_file_store() -> (FileBlobStore, TempDir, ContentDigest) {
    let directory = TempDir::new().expect("the temporal directory");
    let store = FileBlobStore::new(directory.path()).expect("the file store");
    let content = the_content();
    let digest = store
        .put(&content)
        .await
        .expect("the content is stored");
    (store, directory, digest)
}

/// The path the store keeps the blob at: the mutable name behind every read.
fn the_blob_path(store: &FileBlobStore, digest: &ContentDigest) -> PathBuf {
    store.the_path_of(digest)
}

/// Corrupts the stored file **preserving its length**: the mutation the
/// length verdicts cannot see, the one only the digest sees.
fn the_same_size_mutation(store: &FileBlobStore, digest: &ContentDigest) {
    let path = the_blob_path(store, digest);
    let mut bytes = std::fs::read(&path).expect("the stored blob");
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&path, &bytes).expect("the tampered blob");
}

/// Replaces the stored file with **another content of the same length**:
/// the source was changed underneath the digest that names it.
fn the_swapped_source(store: &FileBlobStore, digest: &ContentDigest) {
    let path = the_blob_path(store, digest);
    let mut bytes = std::fs::read(&path).expect("the stored blob");
    for byte in bytes.iter_mut() {
        *byte = byte.wrapping_add(1);
    }
    std::fs::write(&path, &bytes).expect("the replaced blob");
}

/// Truncates the stored file to **half** its length: the rot that steals
/// the tail while the catalog still declares the whole length.
fn the_truncation(store: &FileBlobStore, digest: &ContentDigest) {
    let path = the_blob_path(store, digest);
    let bytes = std::fs::read(&path).expect("the stored blob");
    std::fs::write(&path, &bytes[..bytes.len() / 2]).expect("the truncated blob");
}

/// How many bytes the routes served: the counter of the native double.
/// Every leak these tests catch is a number greater than zero that strict
/// would have kept at zero.
#[derive(Default)]
struct TheCount {
    range_bytes_served: AtomicU64,
    session_bytes_served: AtomicU64,
}

impl TheCount {
    fn range_bytes(&self) -> u64 {
        self.range_bytes_served.load(Ordering::SeqCst)
    }

    fn session_bytes(&self) -> u64 {
        self.session_bytes_served.load(Ordering::SeqCst)
    }
}

/// The hex digest of the bytes, as the store computes it.
fn the_hex_of(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    bytes_to_hex(&hasher.finalize()[..])
}

/// The hex of raw digest bytes.
fn bytes_to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

// ───────────────────────── the strict verdicts ─────────────────────────

/// A same-size mutation must deliver **zero bytes** over a strict range
/// read: what the digest names is not what the disk holds, and a range
/// answer made of corrupted bytes is a leak, whatever the interval.
#[tokio::test]
async fn a_same_size_mutation_delivers_no_bytes_under_strict_range() {
    let (store, _directory, digest) = a_file_store().await;
    the_same_size_mutation(&store, &digest);

    let count = TheCount::default();
    // The range a client would ask, served by the route the handlers use
    // today for `Range`. Under the strict promise it can only be a
    // refusal: the bytes behind the name are not the bytes the name says.
    if let Ok(bytes) = store.read_range(&digest, FRAME, FRAME).await {
        count
            .range_bytes_served
            .fetch_add(bytes.len() as u64, Ordering::SeqCst);
    }
    assert_eq!(
        count.range_bytes(),
        0,
        "STRICT LEAK: a corrupted object delivered {} bytes over Range; \
         strict must refuse, never serve what the digest does not name",
        count.range_bytes()
    );
}

/// A truncated object must deliver **zero bytes** of any interval, while
/// the declared length still says the whole: a range that happens to fit
/// the rot is not a range of the content the catalog names.
#[tokio::test]
async fn a_truncated_object_delivers_no_bytes_under_strict_range() {
    let (store, _directory, digest) = a_file_store().await;
    the_truncation(&store, &digest);

    let count = TheCount::default();
    // The catalog still declares the whole content --four frames--. The
    // client asks a range of the FIRST frame, which still fits the
    // truncated file. Strict: the source disagrees with the declared
    // length, so the verdict comes before any byte, and it is a refusal.
    if let Ok(bytes) = store.read_range(&digest, 0, FRAME).await {
        count
            .range_bytes_served
            .fetch_add(bytes.len() as u64, Ordering::SeqCst);
    }
    assert_eq!(
        count.range_bytes(),
        0,
        "STRICT LEAK: a truncated object delivered {} bytes of a range of \
         the content the catalog still declares whole",
        count.range_bytes()
    );
}

/// A swapped source must deliver **zero bytes** on a whole strict read:
/// another content of the same length is not the content the digest
/// names, whatever the transport says about lengths.
#[tokio::test]
async fn a_swapped_source_delivers_no_bytes_under_strict_whole_read() {
    let (store, _directory, digest) = a_file_store().await;
    the_swapped_source(&store, &digest);

    let count = TheCount::default();
    // The declared length is honest --only the bytes changed--. The whole
    // read is the route `get` would take; the session is the route the
    // streaming serving would take. Strict: neither may emit before the
    // digest of exactly what is served is checked.
    let mut session = store
        .open_read(
            &digest,
            ReadRequest {
                range: None,
                expected_length: None,
            },
        )
        .await
        .expect("the session opens: the lengths agree");
    while let Ok(Some(chunk)) = session.next_chunk().await {
        count
            .session_bytes_served
            .fetch_add(chunk.len() as u64, Ordering::SeqCst);
    }
    assert_eq!(
        count.session_bytes(),
        0,
        "STRICT LEAK: a swapped source delivered {} bytes of another \
         content under the name of the digest",
        count.session_bytes()
    );
}

/// The negative control: **a hash at the end is not pre-verification**.
///
/// The streaming frame that verifies itself while it serves --the route
/// the hot path uses today-- only cuts the transfer at the LAST frame:
/// every frame before the verdict is already out of the process. This
/// control distinguishes "hash while streaming" from "verified before
/// delivering": under strict, the corrupted object must produce zero
/// bytes out; the hash-at-the-end adapter produces the whole body before
/// it notices.
#[tokio::test]
async fn a_hash_at_the_end_stream_is_not_preverification() {
    let (store, _directory, digest) = a_file_store().await;
    the_same_size_mutation(&store, &digest);

    // The adapter of the hot path, in miniature: chunks out of the
    // session, a running hash, and the verdict only when the stream is
    // exhausted. Exactly the shape of the streaming body the apm handler
    // serves today: honest about its cut, unable to unsend a frame.
    let mut session = store
        .open_read(&digest, ReadRequest::default())
        .await
        .expect("the session opens");
    let mut hasher = Sha256::new();
    let mut bytes_out_before_verdict: u64 = 0;
    let mut frames_before_verdict: u64 = 0;
    loop {
        let chunk = session
            .next_chunk()
            .await
            .expect("the transport serves")
            .expect("the stream ends");
        hasher.update(&chunk);
        // The frame is OUT: counted as delivered the moment the adapter
        // hands it to the transfer.
        bytes_out_before_verdict += chunk.len() as u64;
        frames_before_verdict += 1;
        if session.the_info().length == bytes_out_before_verdict {
            // The verdict, at the end: too late for every byte already out.
            let found = bytes_to_hex(&hasher.finalize_reset()[..]);
            if found != session.the_info().digest.value {
                break;
            }
        }
    }
    assert_eq!(
        bytes_out_before_verdict, 0,
        "PREVERIFICATION CONTROL: the hash-at-the-end stream put {} bytes \
         ({} frames) out of the process before its verdict; strict must put \
         zero, because a hash computed while streaming is not a check of \
         what is about to be delivered",
        bytes_out_before_verdict, frames_before_verdict
    );
}

/// The store keeps answering what the digest computes for honest bytes:
/// the control that keeps the fixtures discriminant (the corruption is
/// the variable, not the fixture).
#[test]
fn the_fixtures_are_discriminant() {
    let content = the_content();
    assert_eq!(the_hex_of(&content), {
        let mut hasher = Sha256::new();
        hasher.update(&content);
        bytes_to_hex(&hasher.finalize()[..])
    }, "the helper hashes what it is given");
    assert_ne!(
        {
            let mut swapped = content.clone();
            for byte in swapped.iter_mut() {
                *byte = byte.wrapping_add(1);
            }
            the_hex_of(&swapped)
        },
        the_hex_of(&content),
        "a swapped source of the same length changes the digest"
    );
}
