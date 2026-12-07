//! HSP-417 — [LST-14] The authenticated per-fragment integrity manifest
//! for `Range`.
//!
//! # The red first, and what closed it
//!
//! The strict promise of the platform (HSP-405) is: no byte of client
//! content goes out before the SHA-256 and the length of exactly what is
//! about to be served have been checked. For a `Range` that promise was
//! kept by verifying the **whole** artifact first and carving the window
//! afterwards: correct, but the cost of a 4 KiB range was the whole
//! object, and past the declared spool ceiling the answer was a refusal.
//!
//! The RED of this suite -- `a_small_range_today_demands_the_whole_object_
//! from_the_source`, commit 39cba3e, marked NO ENTREGA -- named that hole
//! with a number: a 4 KiB window of a 2 MiB object cost 2097152 bytes
//! served from the source, against the bounded amplification LST-14
//! promises (135168: the window plus two edge blocks).
//!
//! The delivery (commit 060d481, `hodei_hub::integrity_manifest`) closes
//! the red: a small canonical manifest of block hashes is sealed at
//! publication -- in ONE streaming pass, only after the verdicts of the
//! full SHA-256 and the length -- and a small `Range` then reads ONLY the
//! blocks it needs, verifying each of them COMPLETELY against the sealed
//! table before serving the window. The red assertion is evolved here
//! (the HSP-405 precedent): the same bound, now demanded of the route
//! that carries evidence.
//!
//! What this suite holds:
//!
//! - The guardrails that must survive the delivery: a strict `Range` of a
//!   healthy object serves exactly the asked window, and a mutated block
//!   under a strict `Range` is a refusal without bytes.
//! - The closed red: a small range under a sealed manifest stays inside
//!   the bounded amplification and pays ONE block, not the object.
//! - The falsable question of the task -- "can a manifest of ANOTHER blob
//!   vouch for a corrupted range?" -- is answered NO: a foreign manifest
//!   planted under another blob's name is refused by its binding (digest
//!   and length) before any byte of the source.
//! - The route with its counters (AC#3): without evidence the conservative
//!   strict route takes it (counted as a fallback); with authentic
//!   evidence the manifest route serves the window from one block.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use bytes::Bytes;
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{
    BlobError, BlobReadSession, BlobStore, BlobWriteSession, FileBlobStore, ReadPolicy,
    ReadRequest, ReadSessionInfo, the_manifest_sidecar_name,
};
use hodei_hub::integrity_manifest::{
    self, IntegrityManifestError, RangeEvidence, RangeIntegrityAccounting,
};
use hodei_hub::verified_read::{VerifiedReadError, VerifiedReader};
use tempfile::TempDir;

/// The block size the manifests use: the amplification bound is
/// expressed in blocks of this size.
const BLOCK_SIZE: u64 = 64 * 1024;

/// The object under test: 2 MiB, above the small limit of the reader, so
/// the strict range takes the spool route and reads the whole object.
const OBJECT_LEN: u64 = 2 * 1024 * 1024;

/// The window under test: 4 KiB, a small range.
const RANGE_LEN: u64 = 4 * 1024;

/// The bounded amplification LST-14 promises for a small range: the
/// window plus at most two edge blocks (the blocks at both borders).
const THE_BOUNDED_AMPLIFICATION: u64 = RANGE_LEN + 2 * BLOCK_SIZE;

/// The content under test: a deterministic pattern with a prime period,
/// so every block of the object carries a different hash.
fn the_content_of(length: u64) -> Vec<u8> {
    (0..length).map(|index| (index % 251) as u8).collect()
}

fn the_content() -> Vec<u8> {
    the_content_of(OBJECT_LEN)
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
/// serving: the counter stays at what the reads take. The sidecars are
/// delegated untouched -- they are evidence, not served content.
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

    async fn age(&self, digest: &ContentDigest) -> Result<Option<std::time::Duration>, BlobError> {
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

    async fn put_sidecar(&self, name: &str, bytes: &[u8]) -> Result<(), BlobError> {
        self.inner.put_sidecar(name, bytes).await
    }

    async fn get_sidecar(&self, name: &str) -> Result<Option<Vec<u8>>, BlobError> {
        self.inner.get_sidecar(name).await
    }

    async fn remove_sidecar(&self, name: &str) -> Result<(), BlobError> {
        self.inner.remove_sidecar(name).await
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
    let window = verified
        .the_interval(1000, RANGE_LEN)
        .await
        .expect("the window");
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
// The RED of the task, CLOSED by the delivery: the bound now holds
// ---------------------------------------------------------------------------

/// The red of the task, closed: a small range under the sealed manifest
/// stays inside the bounded amplification and pays ONE block.
///
/// On the base this same assertion failed on purpose (2097152 bytes
/// served for a 4096-byte window): the strict route verified the WHOLE
/// object. The delivery seals a manifest at publication -- after the
/// verdicts of the full SHA-256 and the length, in one pass -- and the
/// range route then reads only the blocks the window touches. The
/// publication pass is not counted here: the bound is about the RANGE.
#[tokio::test]
async fn a_small_range_under_the_sealed_manifest_stays_inside_the_bound() {
    let directory = TempDir::new().expect("the temporal directory");
    let served = Arc::new(AtomicU64::new(0));
    let store = CountingStore {
        inner: FileBlobStore::new(directory.path()).expect("the file store"),
        served: Arc::clone(&served),
    };
    let content = the_content();
    let digest = store
        .inner
        .put(&content)
        .await
        .expect("the content is stored");

    // Publication: the seal is the price paid once, at write time.
    let manifest = integrity_manifest::seal(&store, &digest, OBJECT_LEN, BLOCK_SIZE)
        .await
        .expect("the seal only after the full verdicts");
    assert_eq!(manifest.total_length, OBJECT_LEN);
    assert_eq!(
        manifest.block_hashes.len(),
        (OBJECT_LEN / BLOCK_SIZE) as usize
    );

    // The counter measures the RANGE, not the publication.
    served.store(0, Ordering::SeqCst);

    let window =
        integrity_manifest::the_verified_range(&store, &digest, Some(OBJECT_LEN), 0, RANGE_LEN)
            .await
            .expect("the manifest range of a healthy object");
    assert_eq!(window.bytes, content[..RANGE_LEN as usize]);
    assert_eq!(window.object_length, OBJECT_LEN);
    assert_eq!(window.blocks_in_object, (OBJECT_LEN / BLOCK_SIZE) as u32);
    // The window [0, 4 KiB) touches exactly one block of 64 KiB.
    assert_eq!(window.blocks_read, 1);
    assert_eq!(window.source_bytes_read, BLOCK_SIZE);

    let served = served.load(Ordering::SeqCst);
    assert!(
        served <= THE_BOUNDED_AMPLIFICATION,
        "the manifest range served {served} bytes for a {RANGE_LEN}-byte \
         window; the bound LST-14 promises is {THE_BOUNDED_AMPLIFICATION}"
    );
    // The cost the window declares is the cost that was paid: the
    // counters are the witness (AC#3).
    assert_eq!(served, window.source_bytes_read);
}

// ---------------------------------------------------------------------------
// The falsable question of the task, answered NO
// ---------------------------------------------------------------------------

/// "Can a manifest of ANOTHER blob vouch for a corrupted range?" NO.
///
/// The forger seals blob B, plants B's manifest under blob A's sidecar
/// name, and corrupts A's bytes behind the store. The route asks for the
/// evidence by A's name, checks the BINDING -- the full digest and the
/// length the trusted metadata declares -- and refuses: a foreign
/// manifest is not a fallback signal, it is a refusal, before any byte of
/// the source.
#[tokio::test]
async fn a_manifest_of_another_blob_cannot_vouch_for_a_corrupted_range() {
    let directory = TempDir::new().expect("the temporal directory");
    let served = Arc::new(AtomicU64::new(0));
    let store = CountingStore {
        inner: FileBlobStore::new(directory.path()).expect("the file store"),
        served: Arc::clone(&served),
    };
    let content_a = the_content();
    let digest_a = store.inner.put(&content_a).await.expect("blob A");
    // Blob B: a different length, so the forgery fails the binding twice
    // (digest and length), never once.
    let content_b = the_content_of(OBJECT_LEN / 2);
    let digest_b = store.inner.put(&content_b).await.expect("blob B");
    let manifest_b = integrity_manifest::seal(&store, &digest_b, OBJECT_LEN / 2, BLOCK_SIZE)
        .await
        .expect("B is sealed");

    // The corruption lives behind the store: a same-size mutation of A.
    let path = store.inner.the_path_of(&digest_a);
    let mut bytes = std::fs::read(&path).expect("the stored blob");
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&path, &bytes).expect("the tampered blob");

    // The forgery: B's manifest under A's name.
    store
        .inner
        .put_sidecar(
            &the_manifest_sidecar_name(&digest_a),
            &manifest_b.the_bytes(),
        )
        .await
        .expect("the planted sidecar");
    served.store(0, Ordering::SeqCst);

    let answer =
        integrity_manifest::the_verified_range(&store, &digest_a, Some(OBJECT_LEN), 0, RANGE_LEN)
            .await;
    assert!(
        matches!(answer, Err(IntegrityManifestError::BindingMismatch { .. })),
        "a foreign manifest must be refused by its binding before any \
         byte: {answer:?}"
    );
    assert_eq!(
        served.load(Ordering::SeqCst),
        0,
        "the refusal emits no byte of the source"
    );
}

// ---------------------------------------------------------------------------
// The route and its counters: opt-in, conservative, evidenced
// ---------------------------------------------------------------------------

/// The route pays ONE block with authentic evidence and the WHOLE object
/// without it -- and the counters say which happened (AC#3).
///
/// Opt-in by construction: nothing in the serving path seals or reads a
/// manifest unless it is wired, and a range without evidence takes the
/// conservative strict route of HSP-405 -- consumed as it is, never
/// modified -- counted as a fallback, never a degraded range.
#[tokio::test]
async fn the_route_serves_by_manifest_with_evidence_and_falls_back_without_it() {
    let directory = TempDir::new().expect("the temporal directory");
    let spool = TempDir::new().expect("the spool directory");
    let served = Arc::new(AtomicU64::new(0));
    let the_store = |served: Arc<AtomicU64>| CountingStore {
        inner: FileBlobStore::new(directory.path()).expect("the file store"),
        served,
    };
    let content = the_content();
    let store = the_store(Arc::clone(&served));
    let digest = store
        .inner
        .put(&content)
        .await
        .expect("the content is stored");
    let accounting = RangeIntegrityAccounting::default();

    // Without evidence: the conservative strict route, counted.
    let answer = integrity_manifest::the_range(
        Arc::new(store),
        None,
        spool.path(),
        BLOCK_SIZE,
        &digest,
        Some(OBJECT_LEN),
        1000,
        RANGE_LEN,
        Some(&accounting),
    )
    .await
    .expect("the strict fallback serves a healthy object");
    let RangeEvidence::Strict(verified) = &answer else {
        panic!("without evidence the route must take the strict fallback");
    };
    let window = verified
        .the_interval(1000, RANGE_LEN)
        .await
        .expect("the carved window");
    assert_eq!(window, content[1000..1000 + RANGE_LEN as usize]);
    let snapshot = accounting.the_snapshot();
    assert_eq!(snapshot.strict_fallbacks, 1);
    assert_eq!(snapshot.manifest_ranges_served, 0);
    assert_eq!(snapshot.blocks_read, 0);

    // With evidence: the manifest route, one block, counted. The store
    // is re-opened on the same directory -- the evidence and the blob
    // live side by side, and the route is bound to one store and one
    // digest for its whole life.
    let store = the_store(Arc::clone(&served));
    integrity_manifest::seal(&store, &digest, OBJECT_LEN, BLOCK_SIZE)
        .await
        .expect("the seal");
    served.store(0, Ordering::SeqCst);
    let answer = integrity_manifest::the_range(
        Arc::new(store),
        None,
        spool.path(),
        BLOCK_SIZE,
        &digest,
        Some(OBJECT_LEN),
        1000,
        RANGE_LEN,
        Some(&accounting),
    )
    .await
    .expect("the manifest range");
    let RangeEvidence::Manifest(window) = &answer else {
        panic!("with authentic evidence the route must serve by manifest");
    };
    assert_eq!(window.bytes, content[1000..1000 + RANGE_LEN as usize]);
    assert_eq!(window.blocks_read, 1);
    let snapshot = accounting.the_snapshot();
    assert_eq!(snapshot.manifest_ranges_served, 1);
    assert_eq!(snapshot.blocks_read, 1);
    assert_eq!(snapshot.source_bytes_read, BLOCK_SIZE);
    assert!(
        served.load(Ordering::SeqCst) <= THE_BOUNDED_AMPLIFICATION,
        "the manifest range stayed inside the bound"
    );
}
