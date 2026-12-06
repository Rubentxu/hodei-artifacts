//! HSP-417 — [LST-14] The authenticated per-fragment integrity manifest
//! for `Range`, taken **red first**.
//!
//! The strict promise of the platform (HSP-405) is: no byte of client
//! content goes out before the SHA-256 and the length of exactly what is
//! about to be served have been checked. For a `Range` that promise is
//! kept today by verifying the **whole** artifact first and carving the
//! window afterwards: correct, but the cost of a 4 KiB range is the
//! whole object -- disk spool included --, and past the declared spool
//! ceiling the answer is a refusal.
//!
//! LST-14 delivers the escape: a small authenticated manifest of block
//! hashes, bound to the full SHA-256 digest, the length, the order and
//! the version of the artifact verified at publication. A small `Range`
//! then reads ONLY the blocks it needs, verifies each of them COMPLETELY
//! before serving the requested window, and falls back to the conservative
//! strict route when the evidence is absent or obsolete.
//!
//! What this suite holds against the routes of the base (`aaacc1b`):
//!
//! - `a_small_range_today_demands_the_whole_object_from_the_source` is
//!   the RED of the task: the only `Range` route today -- the strict
//!   reader of the transfer seam -- serves a 4 KiB window of a 2 MiB
//!   object by reading the WHOLE object from the source (2097152 bytes),
//!   while the bounded amplification LST-14 promises is the window plus
//!   at most two edge blocks (135168 bytes). The red fails on purpose:
//!   this commit delivers NO manifest. It is the hole, named, with a
//!   number.
//! - The guardrails pin the contract that must survive the delivery: a
//!   mutated block under a strict `Range` is a refusal without bytes
//!   (today the seam verifies the whole and refuses), and a healthy
//!   strict `Range` serves exactly the asked window.
//!
//! The falsable question of the task -- "can a manifest of ANOTHER blob
//! vouch for a corrupted range?" -- is answered by the delivery's focus
//! tests: the manifest binds the full digest and the length, and a
//! foreign or tampered binding is a refusal before any byte.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use bytes::Bytes;
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{
    BlobError, BlobReadSession, BlobStore, BlobWriteSession, FileBlobStore, ReadPolicy,
    ReadRequest, ReadSessionInfo,
};
use hodei_hub::verified_read::{VerifiedReadError, VerifiedReader};
use tempfile::TempDir;

/// The block size the laboratory's manifests will use once delivered:
/// the bound of the amplification is expressed in blocks of this size.
const BLOCK_SIZE: u64 = 64 * 1024;

/// The object under test: 2 MiB, above the small limit of the reader, so
/// the strict range takes the spool route and reads the whole object.
const OBJECT_LEN: u64 = 2 * 1024 * 1024;

/// The window under test: 4 KiB, a small range.
const RANGE_LEN: u64 = 4 * 1024;

/// The bounded amplification LST-14 promises for a small range: the
/// window plus at most two edge blocks (the blocks at both borders).
const THE_BOUNDED_AMPLIFICATION: u64 = RANGE_LEN + 2 * BLOCK_SIZE;

/// The content under test: a deterministic pattern, so every test knows
/// exactly which bytes a window must carry.
fn the_content() -> Vec<u8> {
    (0u8..=255).cycle().take(OBJECT_LEN as usize).collect()
}

/// The counting double of a read session: every chunk it serves is
/// counted, and nothing else changes.
struct CountingSession {
    inner: Box<dyn BlobReadSession>,
    served: Arc<AtomicU64>,
}

#[async_trait]
impl BlobReadSession for CountingSession {
    fn the_info(&self) -> &ReadSessionInfo {
        self.inner.the_info()
    }

    async fn next_chunk(&mut self) -> Result<Option<Bytes>, BlobError> {
        let chunk = self.inner.next_chunk().await?;
        if let Some(chunk) = &chunk {
            self.served.fetch_add(chunk.len() as u64, Ordering::SeqCst);
        }
        Ok(chunk)
    }

    fn bytes_read(&self) -> u64 {
        self.inner.bytes_read()
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        self.inner.close().await
    }
}

/// The counting store: every byte a read serves is counted into the
/// shared counter, and the sessions count their chunks. Writing is not
/// serving: the counter stays at what the reads take.
struct CountingStore {
    inner: FileBlobStore,
    served: Arc<AtomicU64>,
}

#[async_trait]
impl BlobStore for CountingStore {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        self.get_with(digest, ReadPolicy::Verify).await
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        self.inner.exists(digest).await
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin().await
    }

    async fn begin_declared(
        &self,
        expected: &ContentDigest,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin_declared(expected).await
    }

    async fn resume(
        &self,
        handle: &str,
        written: u64,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.resume(handle, written).await
    }

    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        let bytes = self.inner.get_with(digest, policy).await?;
        self.served.fetch_add(bytes.len() as u64, Ordering::SeqCst);
        Ok(bytes)
    }

    async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
        self.inner.length(digest).await
    }

    async fn age(
        &self,
        digest: &ContentDigest,
    ) -> Result<Option<std::time::Duration>, BlobError> {
        self.inner.age(digest).await
    }

    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        let bytes = self.inner.read_range(digest, offset, length).await?;
        self.served.fetch_add(bytes.len() as u64, Ordering::SeqCst);
        Ok(bytes)
    }

    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        let session = self.inner.open_read(digest, request).await?;
        Ok(Box::new(CountingSession {
            inner: session,
            served: Arc::clone(&self.served),
        }))
    }

    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.inner.verify(digest).await
    }

    fn reclaimer(&self) -> Option<&dyn hodei_hub::reclaim::BlobReclaim> {
        self.inner.reclaimer()
    }

    fn conditional(&self) -> Option<&dyn hodei_hub::reclaim::ConditionalBlob> {
        self.inner.conditional()
    }

    fn the_write_hash_ledger(&self) -> Option<&hodei_hub::blob::WriteHashLedger> {
        self.inner.the_write_hash_ledger()
    }
}

// ---------------------------------------------------------------------------
// The guardrails: the contract that must survive the delivery
// ---------------------------------------------------------------------------

/// The strict range of a healthy object serves exactly the asked window
/// (the base's promise, kept by the seam and by the delivery alike).
#[tokio::test]
async fn the_strict_range_of_a_healthy_object_serves_the_exact_window() {
    let directory = TempDir::new().expect("the temporal directory");
    let store = FileBlobStore::new(directory.path()).expect("the file store");
    let content = the_content();
    let digest = store.put(&content).await.expect("the content is stored");

    let spool = TempDir::new().expect("the spool directory");
    let reader = VerifiedReader::strict(Arc::new(store), None, spool.path(), BLOCK_SIZE);
    let verified = reader
        .the_range(&digest, Some(OBJECT_LEN), 1000, RANGE_LEN)
        .await
        .expect("the strict range");
    let window = verified.the_interval(1000, RANGE_LEN).await.expect("the window");
    assert_eq!(window, content[1000..1000 + RANGE_LEN as usize]);
}

/// A same-size mutation of a block under a strict range is a refusal
/// without bytes: the base keeps it by verifying the whole; the delivery
/// keeps it by verifying every block it serves, completely.
#[tokio::test]
async fn a_mutated_block_under_a_strict_range_is_a_refusal_without_bytes() {
    let directory = TempDir::new().expect("the temporal directory");
    let store = FileBlobStore::new(directory.path()).expect("the file store");
    let content = the_content();
    let digest = store.put(&content).await.expect("the content is stored");

    // The mutation lives behind the store, at the middle of the object:
    // the window asked is far from it, and only the digest sees it.
    let path = store.the_path_of(&digest);
    let mut bytes = std::fs::read(&path).expect("the stored blob");
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&path, &bytes).expect("the tampered blob");

    let spool = TempDir::new().expect("the spool directory");
    let reader = VerifiedReader::strict(Arc::new(store), None, spool.path(), BLOCK_SIZE);
    let answer = reader
        .the_range(&digest, Some(OBJECT_LEN), 1000, RANGE_LEN)
        .await;
    assert!(
        matches!(
            answer,
            Err(VerifiedReadError::Store(BlobError::Corrupted { .. }))
        ),
        "the mutation must be a Corrupted refusal before any byte: {answer:?}"
    );
}

// ---------------------------------------------------------------------------
// The RED of the task: the small range costs the whole object today
// ---------------------------------------------------------------------------

/// RED (NO ENTREGA): a 4 KiB range of a 2 MiB object demands the WHOLE
/// object from the source.
///
/// The only `Range` route of the base is the strict reader of the
/// transfer seam: with no block manifest to trust, it verifies the whole
/// artifact first -- here, 2097152 bytes streamed from the source -- and
/// carves the window afterwards. The bounded amplification LST-14
/// promises for a small range is the window plus at most two edge blocks
/// (135168 bytes): the assertion below fails on the base on purpose, and
/// this commit delivers NO manifest. It is the hole, named, with a
/// number.
#[tokio::test]
async fn a_small_range_today_demands_the_whole_object_from_the_source() {
    let directory = TempDir::new().expect("the temporal directory");
    let served = Arc::new(AtomicU64::new(0));
    let store = CountingStore {
        inner: FileBlobStore::new(directory.path()).expect("the file store"),
        served: Arc::clone(&served),
    };
    let content = the_content();
    let digest = store.inner.put(&content).await.expect("the content is stored");

    let spool = TempDir::new().expect("the spool directory");
    let reader = VerifiedReader::strict(
        Arc::new(store),
        None,
        spool.path(),
        BLOCK_SIZE,
    );
    let verified = reader
        .the_range(&digest, Some(OBJECT_LEN), 0, RANGE_LEN)
        .await
        .expect("the strict range serves a healthy object");
    // The window is still exactly the asked one: the red is about the
    // COST, not about the bytes.
    let window = verified.the_interval(0, RANGE_LEN).await.expect("the window");
    assert_eq!(window, content[..RANGE_LEN as usize]);

    let served = served.load(Ordering::SeqCst);
    assert!(
        served <= THE_BOUNDED_AMPLIFICATION,
        "ROJO (NO ENTREGA, HSP-417): the strict range served {served} bytes \
         from the source for a {RANGE_LEN}-byte window of a {OBJECT_LEN}-byte \
         object; the bounded amplification LST-14 promises is at most \
         {THE_BOUNDED_AMPLIFICATION} (the window plus two edge blocks of \
         {BLOCK_SIZE}). The base verifies the WHOLE object for any range: \
         the per-fragment manifest is not delivered yet."
    );
}