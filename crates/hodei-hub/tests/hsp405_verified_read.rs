//! HSP-405 [LST-03]: the verified read contract, **strict by default**.
//!
//! The strict promise of the platform is: **no byte of client content goes
//! out before the SHA-256 and the length of exactly what is about to be
//! served have been checked**. These tests hold that promise against the
//! verified read of the hub, on the native file store, under a
//! deterministic corruption -- a same-size mutation, a truncation and a
//! swapped source, whole reads and `Range` reads -- with a native double
//! that counts bytes and operations.
//!
//! ROJO at `6751fb9` (commit `f6f31fc`): the routes that served content
//! then answered corrupted bytes as if they were the asked ones --
//! `read_range` delivered the mutated bytes over `Range`, a truncated
//! source delivered the first frame under a whole-length declaration, a
//! swapped source delivered the whole body, and the hash-at-the-end
//! stream put every frame out before its verdict. This suite now holds
//! the strict verdict on those same corruptions: **zero bytes**.

use std::path::PathBuf;
use std::sync::Arc;

use hodei_evidence::ContentDigest;
use hodei_hub::BlobError;
use hodei_hub::blob::{BlobStore, FileBlobStore, ReadRequest};
use hodei_hub::verified_read::{VerifiedReadError, VerifiedReader};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// One frame of the streaming route: the transport chunk (HSP-401).
const FRAME: u64 = 64 * 1024;

/// The small limit of these tests: the fixture content is comfortably
/// above it, so the spool route carries the whole verdicts.
const THE_SMALL_BYTES: u64 = 64 * 1024;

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
    let digest = store.put(&content).await.expect("the content is stored");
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

/// A strict reader over the store, with its own temporal spool.
fn a_strict_reader(store: FileBlobStore, spool: &TempDir) -> VerifiedReader {
    VerifiedReader::strict(Arc::new(store), None, spool.path(), THE_SMALL_BYTES)
}

/// The hex digest of the bytes, as the store computes it.
fn the_hex_of(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
}

/// The strict refusals leave no private spool behind: the cleanup, counted.
fn the_spool_dir_is_clean(spool: &TempDir) {
    let leftovers = std::fs::read_dir(spool.path())
        .expect("the spool directory")
        .count();
    assert_eq!(
        leftovers, 0,
        "a refused read left {} private spool files behind",
        leftovers
    );
}

// ───────────────────────── the strict verdicts ─────────────────────────

/// A same-size mutation must deliver **zero bytes** under a strict range
/// read: what the digest names is not what the disk holds, and strict
/// refuses instead of serving the corrupted interval.
#[tokio::test]
async fn a_same_size_mutation_delivers_no_bytes_under_strict_range() {
    let (store, _directory, digest) = a_file_store().await;
    the_same_size_mutation(&store, &digest);

    let spool = TempDir::new().expect("the spool directory");
    let reader = a_strict_reader(store, &spool);
    let answer = reader
        .the_range(&digest, Some(the_content().len() as u64), FRAME, FRAME)
        .await;
    assert!(
        matches!(
            answer,
            Err(VerifiedReadError::Store(BlobError::Corrupted { .. }))
        ),
        "STRICT LEAK: a corrupted object was not refused over Range: {answer:?}"
    );
    the_spool_dir_is_clean(&spool);
}

/// A truncated object must deliver **zero bytes** of any interval, while
/// the declared length still says the whole: strict refuses at open,
/// before the first byte, because the source disagrees with the length
/// the catalog declares.
#[tokio::test]
async fn a_truncated_object_delivers_no_bytes_under_strict_range() {
    let (store, _directory, digest) = a_file_store().await;
    the_truncation(&store, &digest);

    let spool = TempDir::new().expect("the spool directory");
    let reader = a_strict_reader(store, &spool);
    let answer = reader
        .the_range(&digest, Some(the_content().len() as u64), 0, FRAME)
        .await;
    assert!(
        matches!(
            answer,
            Err(VerifiedReadError::Store(BlobError::LengthMismatch { .. }))
        ),
        "STRICT LEAK: a truncated object was not refused before any byte: {answer:?}"
    );
    the_spool_dir_is_clean(&spool);
}

/// A swapped source must deliver **zero bytes** on a whole strict read:
/// another content of the same length is not the content the digest
/// names, whatever the transport says about lengths.
#[tokio::test]
async fn a_swapped_source_delivers_no_bytes_under_strict_whole_read() {
    let (store, _directory, digest) = a_file_store().await;
    the_swapped_source(&store, &digest);

    let spool = TempDir::new().expect("the spool directory");
    let reader = a_strict_reader(store, &spool);
    let answer = reader.the_whole(&digest, None).await;
    assert!(
        matches!(
            answer,
            Err(VerifiedReadError::Store(BlobError::Corrupted { .. }))
        ),
        "STRICT LEAK: a swapped source was not refused on the whole read: {answer:?}"
    );
    the_spool_dir_is_clean(&spool);
}

/// The negative control: **a hash at the end is not pre-verification**.
///
/// The streaming frame that verifies itself while it serves -- the shape
/// the hot path used to take -- only cuts the transfer at the LAST
/// frame: every frame before the verdict is already out of the process.
/// This test keeps that behavior visible on purpose, and holds it
/// against the strict route on the same corrupted object: the
/// hash-at-the-end adapter puts frames out, strict puts zero.
#[tokio::test]
async fn a_hash_at_the_end_stream_is_not_preverification() {
    let (store, _directory, digest) = a_file_store().await;
    the_same_size_mutation(&store, &digest);

    // The adapter of the old hot path, in miniature: chunks out of the
    // session, a running hash, and the verdict only when the stream is
    // exhausted. Honest about its cut, unable to unsend a frame.
    let mut session = store
        .open_read(&digest, ReadRequest::default())
        .await
        .expect("the session opens");
    let mut hasher = Sha256::new();
    let mut bytes_out_before_verdict: u64 = 0;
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
        if session.the_info().length == bytes_out_before_verdict {
            let found = the_hex_of(&hasher.finalize_reset()[..]);
            if found != session.the_info().digest.value {
                break;
            }
        }
    }
    assert!(
        bytes_out_before_verdict > 0,
        "the hash-at-the-end adapter must be seen putting bytes out before \
         its verdict, or the control proves nothing"
    );

    // The same corrupted object, the strict route: zero bytes.
    let spool = TempDir::new().expect("the spool directory");
    let reader = a_strict_reader(store, &spool);
    let answer = reader.the_whole(&digest, None).await;
    assert!(
        matches!(
            answer,
            Err(VerifiedReadError::Store(BlobError::Corrupted { .. }))
        ),
        "strict must refuse the corrupted object outright: {answer:?}"
    );
    the_spool_dir_is_clean(&spool);
}

/// The verdicts are named: a strict range past the content is a length
/// refusal, and the spool of a refused read leaves nothing behind.
#[tokio::test]
async fn a_range_past_the_content_is_refused_and_leaves_nothing() {
    let (store, _directory, digest) = a_file_store().await;

    let spool = TempDir::new().expect("the spool directory");
    let reader = a_strict_reader(store, &spool);
    let answer = reader
        .the_range(
            &digest,
            Some(the_content().len() as u64),
            0,
            the_content().len() as u64 + 1,
        )
        .await;
    assert!(
        matches!(
            answer,
            Err(VerifiedReadError::Store(BlobError::LengthMismatch { .. }))
        ),
        "a range past the content is a length refusal: {answer:?}"
    );
    the_spool_dir_is_clean(&spool);
}

/// The fixtures are discriminant: the corruption is the variable, not
/// the fixture. A strict read of the **healthy** content serves exactly
/// the asked window from the verified whole.
#[tokio::test]
async fn a_strict_range_of_healthy_content_serves_the_window() {
    let (store, _directory, digest) = a_file_store().await;

    let spool = TempDir::new().expect("the spool directory");
    let reader = a_strict_reader(store, &spool);
    let content = reader
        .the_range(&digest, Some(the_content().len() as u64), FRAME, 4096)
        .await
        .expect("the verified range");
    let window = content.the_interval(FRAME, 4096).await.expect("the window");
    assert_eq!(
        window,
        the_content()[FRAME as usize..FRAME as usize + 4096].to_vec(),
        "the window is exactly what was asked"
    );
    assert_eq!(the_hex_of(&window), {
        let mut hasher = Sha256::new();
        hasher.update(&the_content()[FRAME as usize..FRAME as usize + 4096]);
        let digest = hasher.finalize();
        digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    });
    drop(content);
}
