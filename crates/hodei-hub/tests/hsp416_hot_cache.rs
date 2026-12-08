//! HSP-416 — [LST-13] The local hot cache of verified content, by digest.
//!
//! # The red first, and what closes it
//!
//! Today every read of a digest travels to the content authority, no
//! matter how many times the same bytes were read a moment before: two
//! downloads of one artifact are two backend reads. The hot cache is an
//! OPT-IN decorator of [`BlobStore`] — mounted BEHIND the verified reader
//! (HSP-405), never in front of it — that keeps already-verified content
//! on a local ephemeral disk under a byte quota, so the second read of a
//! digest is served locally and the source is paid once.
//!
//! THE RED of this suite, commit at base `80a2b48`, is marked NO ENTREGA:
//! `hodei_hub::hot_cache` does not exist yet (E0432), so the oracle focal
//! cannot even compile. It becomes the deterministic number of the
//! delivery: two reads of one digest, ONE backend read.
//!
//! What this suite holds (the contract the delivery must keep):
//!
//! - The oracle: two equivalent reads of one digest hit the source ONCE
//!   (AC#3: fewer operations on the backend, counted — never a
//!   throughput benchmark).
//! - The falsable question of the task — "can a revocation be undone by
//!   a cache hit?" — is answered NO, with its limit declared: authorization
//!   and trust are resolved per request BEFORE any store is touched (the
//!   cache sits behind them and cannot answer for them), and content
//!   deleted at the source is not served once the entry's revalidation
//!   lease has run; with the strict lease (`0`) every hit revalidates and
//!   the answer is NO with no window at all.
//! - A corrupted local copy is discarded and recovered through the
//!   verified path; eviction respects the byte quota with recency;
//!   a cancelled pull-through leaves no partial entry; losing the cache
//!   directory is cold, never an error; concurrent misses of one digest
//!   fetch the source ONCE (singleflight).
//! - What is NEVER cached: unverified reads (`Trust` policy), the write
//!   route, permission or trust metadata — the cache keys are content
//!   digests and nothing else.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{
    BlobError, BlobReadSession, BlobStore, BlobWriteSession, FileBlobStore, ReadPolicy, ReadRequest,
};
use hodei_hub::hot_cache::{HotBlobCache, HotCacheConfig};
use hodei_hub::verified_read::VerifiedReader;
use tempfile::TempDir;

/// The content under test: a deterministic pattern, so every object has
/// its own digest and the bytes are checkable without fixtures.
fn the_content_of(length: usize) -> Vec<u8> {
    (0..length).map(|index| (index % 251) as u8).collect()
}

/// The counting double of the source: the same store it wraps, plus the
/// number of times each operation reached it. The cache is judged by
/// these numbers, never by a clock.
struct CountingSource {
    inner: FileBlobStore,
    /// `get`/`get_with(Verify)`: the expensive read of the bytes.
    verified_reads: AtomicU64,
    /// `get_with(Trust)`: a read that checks nothing.
    unverified_reads: AtomicU64,
    /// `exists`: the metadata ask.
    exists_asks: AtomicU64,
    /// `length`: the metadata ask.
    length_asks: AtomicU64,
    /// `read_range`: the partial read.
    range_reads: AtomicU64,
    /// `open_read`: the native session open.
    session_opens: AtomicU64,
    /// How long one verified read takes, in milliseconds: it widens
    /// the singleflight window so concurrent misses really overlap.
    the_read_takes_ms: AtomicU64,
}

impl CountingSource {
    fn over(inner: FileBlobStore) -> Arc<Self> {
        Arc::new(Self {
            inner,
            verified_reads: AtomicU64::new(0),
            unverified_reads: AtomicU64::new(0),
            exists_asks: AtomicU64::new(0),
            length_asks: AtomicU64::new(0),
            range_reads: AtomicU64::new(0),
            session_opens: AtomicU64::new(0),
            the_read_takes_ms: AtomicU64::new(0),
        })
    }

    fn the_verified_reads(&self) -> u64 {
        self.verified_reads.load(Ordering::SeqCst)
    }

    fn the_unverified_reads(&self) -> u64 {
        self.unverified_reads.load(Ordering::SeqCst)
    }

    fn the_exists_asks(&self) -> u64 {
        self.exists_asks.load(Ordering::SeqCst)
    }

    fn the_range_reads(&self) -> u64 {
        self.range_reads.load(Ordering::SeqCst)
    }

    fn the_session_opens(&self) -> u64 {
        self.session_opens.load(Ordering::SeqCst)
    }

    fn the_path_of(&self, digest: &ContentDigest) -> std::path::PathBuf {
        self.inner.the_path_of(digest)
    }
}

#[async_trait]
impl BlobStore for CountingSource {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        self.get_with(digest, ReadPolicy::Verify).await
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        self.exists_asks.fetch_add(1, Ordering::SeqCst);
        self.inner.exists(digest).await
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin().await
    }

    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        if policy == ReadPolicy::Verify {
            self.verified_reads.fetch_add(1, Ordering::SeqCst);
            let delay_ms = self.the_read_takes_ms.load(Ordering::SeqCst);
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
        } else {
            self.unverified_reads.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.get_with(digest, policy).await
    }

    async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
        self.length_asks.fetch_add(1, Ordering::SeqCst);
        self.inner.length(digest).await
    }

    async fn age(&self, digest: &ContentDigest) -> Result<Option<Duration>, BlobError> {
        self.inner.age(digest).await
    }

    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        self.range_reads.fetch_add(1, Ordering::SeqCst);
        self.inner.read_range(digest, offset, length).await
    }

    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        self.session_opens.fetch_add(1, Ordering::SeqCst);
        self.inner.open_read(digest, request).await
    }

    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.inner.verify(digest).await
    }
}

/// The rig: one source store (real files, counted) and one cache over it.
struct TheRig {
    _source_dir: TempDir,
    _cache_dir: TempDir,
    source: Arc<CountingSource>,
    cache: Arc<HotBlobCache>,
}

/// Builds the rig with the given cache shape.
async fn the_rig_with(config_of: impl FnOnce(std::path::PathBuf) -> HotCacheConfig) -> TheRig {
    let source_dir = TempDir::new().expect("the source directory");
    let cache_dir = TempDir::new().expect("the cache directory");
    let source =
        CountingSource::over(FileBlobStore::new(source_dir.path()).expect("the source store"));
    let config = config_of(cache_dir.path().to_path_buf());
    let cache = Arc::new(
        HotBlobCache::open(Arc::clone(&source) as Arc<dyn BlobStore>, config)
            .expect("the hot cache"),
    );
    TheRig {
        _source_dir: source_dir,
        _cache_dir: cache_dir,
        source,
        cache,
    }
}

/// The default rig: the cache as it ships (lease of five seconds).
async fn the_rig() -> TheRig {
    the_rig_with(HotCacheConfig::over).await
}

/// The strict rig: the revalidation lease of zero — every hit asks the
/// source whether the content is still there. It is the profile where
/// the answer to the falsable question has NO window.
async fn the_strict_rig() -> TheRig {
    the_rig_with(|cache| HotCacheConfig {
        entry_lease: Duration::ZERO,
        ..HotCacheConfig::over(cache)
    })
    .await
}

/// Puts one object into the source directly, returning its digest.
async fn the_source_holds(source: &CountingSource, bytes: &[u8]) -> ContentDigest {
    source
        .put(bytes)
        .await
        .expect("the source holds the content")
}

// ---------------------------------------------------------------------------
// The oracle (AC#3): fewer operations on the backend, counted.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn two_reads_of_one_digest_hit_the_source_once() {
    let rig = the_rig().await;
    let bytes = the_content_of(4096);
    let digest = the_source_holds(&rig.source, &bytes).await;

    let first = rig.cache.get(&digest).await.expect("the first read");
    let second = rig.cache.get(&digest).await.expect("the second read");

    assert_eq!(first, bytes);
    assert_eq!(second, bytes);
    // THE ORACLE: at base this is 2. The delivery makes it 1: the second
    // read is a hit, and the source is paid once for the content.
    assert_eq!(
        rig.source.the_verified_reads(),
        1,
        "two equivalent reads must cost the source ONE read"
    );
    let (entries, reserved) = rig.cache.the_entries();
    assert_eq!(entries, 1);
    assert_eq!(reserved, bytes.len() as u64);
}

// ---------------------------------------------------------------------------
// The falsable question: can a revocation be undone by a cache hit?
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_deleted_content_is_not_served_by_the_cache() {
    let rig = the_strict_rig().await;
    let bytes = the_content_of(2048);
    let digest = the_source_holds(&rig.source, &bytes).await;
    let served = rig.cache.get(&digest).await.expect("the warming read");
    assert_eq!(served, bytes);

    // The content is revoked at the source: the blob is gone from the
    // authority. The authorization layer sits in front of the cache in
    // production, so this is the only revocation a cache could ever see.
    std::fs::remove_file(rig.source.the_path_of(&digest)).expect("the source blob is deleted");

    // Strict profile: the hit revalidates first, and the source says no.
    // A cache hit does NOT undo the deletion.
    let after = rig.cache.get(&digest).await;
    match after {
        Err(BlobError::NotFound) => {}
        other => panic!("the deleted content must not be served by the cache: got {other:?}"),
    }
    // The revalidation was the ask the cache made (one metadata ask),
    // and no further byte read happened.
    assert_eq!(rig.source.the_verified_reads(), 1);
    assert_eq!(rig.source.the_exists_asks(), 1);
    // The entry is gone: the cache does not keep serving a ghost.
    let (entries, reserved) = rig.cache.the_entries();
    assert_eq!((entries, reserved), (0, 0));
    // And a later read is cold again, not a cached lie: a miss asks
    // the source for the bytes, never for a cached answer.
    assert!(rig.cache.get(&digest).await.is_err());
    assert_eq!(rig.source.the_exists_asks(), 1);
    assert_eq!(rig.source.the_verified_reads(), 2);
}

#[tokio::test]
async fn the_lease_bounds_how_long_a_deletion_stays_invisible() {
    let rig = the_rig_with(|cache| HotCacheConfig {
        entry_lease: Duration::from_millis(120),
        ..HotCacheConfig::over(cache)
    })
    .await;
    let bytes = the_content_of(1024);
    let digest = the_source_holds(&rig.source, &bytes).await;
    let warmed = rig.cache.get(&digest).await.expect("the warming read");
    assert_eq!(warmed, bytes);

    // The deletion happens while the lease is alive.
    std::fs::remove_file(rig.source.the_path_of(&digest)).expect("the source blob is deleted");

    // WITHIN the lease the hit is served: this is the declared limit of
    // the mechanism, the same shape as the trust admission lease — the
    // window is bounded by configuration, and `0` closes it.
    let within = rig
        .cache
        .get(&digest)
        .await
        .expect("the hit inside the lease");
    assert_eq!(within, bytes);
    assert_eq!(rig.source.the_verified_reads(), 1);

    // PAST the lease the entry revalidates, learns the deletion, and
    // dies: the masking window is the lease, never longer.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let past = rig.cache.get(&digest).await;
    assert!(matches!(past, Err(BlobError::NotFound)));
    let (entries, _) = rig.cache.the_entries();
    assert_eq!(entries, 0);
}

// ---------------------------------------------------------------------------
// Integrity of the local copy (AC#2): corrupt local is discarded and
// recovered through the verified path.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_corrupted_local_copy_is_discarded_and_recovered() {
    let rig = the_rig().await;
    let bytes = the_content_of(4096);
    let digest = the_source_holds(&rig.source, &bytes).await;
    let warmed = rig.cache.get(&digest).await.expect("the warming read");
    assert_eq!(warmed, bytes);

    // Bit rot on the ephemeral disk: the LOCAL copy no longer matches
    // its digest. The durable source is untouched.
    let entry_path = rig.cache.the_entry_path(&digest);
    std::fs::write(&entry_path, vec![0u8; bytes.len()]).expect("the local copy is corrupted");

    // The hit path verifies what it serves: the corrupt copy is
    // discarded, the source is read through the verified path, and the
    // caller sees the real bytes — never the rot.
    let served = rig.cache.get(&digest).await.expect("the read after rot");
    assert_eq!(served, bytes);
    assert_eq!(rig.source.the_verified_reads(), 2);

    // The cache heals itself: the entry is the content again.
    let healed = rig.cache.get(&digest).await.expect("the healed hit");
    assert_eq!(healed, bytes);
    assert_eq!(rig.source.the_verified_reads(), 2);
    let on_disk = std::fs::read(&entry_path).expect("the restored entry");
    assert_eq!(ContentDigest::of_bytes(&on_disk), digest);

    // And through the production seam — the strict verified reader over
    // the decorated store — the bytes are the verified ones.
    let spool = TempDir::new().expect("the spool");
    let reader = VerifiedReader::strict(
        Arc::clone(&rig.cache) as Arc<dyn BlobStore>,
        None,
        spool.path(),
        64 * 1024 * 1024,
    );
    let content = reader
        .the_whole(&digest, None)
        .await
        .expect("the verified read over the cache");
    let served_bytes = content
        .the_interval(0, bytes.len() as u64)
        .await
        .expect("the verified bytes");
    assert_eq!(served_bytes, bytes);
}

#[tokio::test]
async fn corrupted_local_copy_recovers_directly_via_open_read_and_verified_reader() {
    let rig = the_rig().await;
    let bytes = the_content_of(4096);
    let digest = the_source_holds(&rig.source, &bytes).await;
    let warmed = rig.cache.get(&digest).await.expect("warming read");
    assert_eq!(warmed, bytes);
    assert_eq!(rig.source.the_verified_reads(), 1);
    assert_eq!(rig.source.the_session_opens(), 0);

    // Corrupt cached bytes in-place while preserving exact length.
    let entry_path = rig.cache.the_entry_path(&digest);
    let mut corrupted = bytes.clone();
    corrupted[0] ^= 0xff;
    corrupted[bytes.len() / 2] ^= 0x55;
    assert_eq!(corrupted.len(), bytes.len());
    std::fs::write(&entry_path, &corrupted).expect("corrupt local copy in place");

    // Immediately read via VerifiedReader::strict without calling cache.get() first.
    let spool = TempDir::new().expect("spool directory");
    let reader = VerifiedReader::strict(
        Arc::clone(&rig.cache) as Arc<dyn BlobStore>,
        None,
        spool.path(),
        64 * 1024 * 1024,
    );
    let content = reader
        .the_whole(&digest, None)
        .await
        .expect("strict verified reader must recover from origin on cached bit-rot");
    let served = content
        .the_interval(0, bytes.len() as u64)
        .await
        .expect("verified bytes");
    assert_eq!(served, bytes);
    assert_eq!(
        rig.source.the_session_opens(),
        1,
        "origin session open counter must increment by 1 on fallback"
    );
    assert_eq!(
        std::fs::read(&entry_path).expect("healed cached entry"),
        bytes,
        "corrupted local copy must be discarded and replaced by verified bytes"
    );

    // Subsequent strict read hits the healed cache without touching origin.
    let second_content = reader
        .the_whole(&digest, None)
        .await
        .expect("healed cache hit");
    assert_eq!(
        second_content
            .the_interval(0, bytes.len() as u64)
            .await
            .expect("healed bytes"),
        bytes
    );
    assert_eq!(rig.source.the_session_opens(), 1);

    // Corrupt again in-place with the exact same length and immediately call
    // open_read(..., ReadRequest::default()) without calling cache.get() first.
    std::fs::write(&entry_path, &corrupted).expect("corrupt local copy again");
    let mut session = rig
        .cache
        .open_read(&digest, ReadRequest::default())
        .await
        .expect("open_read falls back to origin on cached bit-rot");
    assert!(
        !entry_path.exists(),
        "corrupted cached file must be discarded immediately on open"
    );
    assert_eq!(rig.cache.the_entries(), (0, 0));
    assert_eq!(
        rig.source.the_session_opens(),
        2,
        "origin session open counter must increment by 1 on fallback"
    );

    let mut recovered = Vec::new();
    while let Some(chunk) = session.next_chunk().await.expect("recovered chunk") {
        recovered.extend_from_slice(&chunk);
    }
    assert_eq!(recovered, bytes);
    assert_eq!(rig.cache.the_entries(), (1, bytes.len() as u64));

    // A subsequent streaming read hits the healed cache.
    let mut cached_session = rig
        .cache
        .open_read(&digest, ReadRequest::default())
        .await
        .expect("cached session after healing");
    let mut again = Vec::new();
    while let Some(chunk) = cached_session.next_chunk().await.expect("cached chunk") {
        again.extend_from_slice(&chunk);
    }
    assert_eq!(again, bytes);
    assert_eq!(rig.source.the_session_opens(), 2);
}

// ---------------------------------------------------------------------------
// Quota, eviction and recency (AC#2): the reserve is bounded.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn eviction_keeps_the_reserve_under_its_byte_quota_and_prefers_recency() {
    let rig = the_rig_with(|cache| HotCacheConfig {
        max_bytes: 3000,
        max_entries: 64,
        ..HotCacheConfig::over(cache)
    })
    .await;
    let one = the_content_of(900);
    let two = the_content_of(950);
    let three = the_content_of(1000);
    let four = the_content_of(1100);
    let one_digest = the_source_holds(&rig.source, &one).await;
    let two_digest = the_source_holds(&rig.source, &two).await;
    let three_digest = the_source_holds(&rig.source, &three).await;
    let four_digest = the_source_holds(&rig.source, &four).await;

    rig.cache.get(&one_digest).await.expect("one");
    rig.cache.get(&two_digest).await.expect("two");
    rig.cache.get(&three_digest).await.expect("three");
    // Recency: `one` is touched, `two` becomes the least recent.
    rig.cache.get(&one_digest).await.expect("one again");

    // The fourth admission must evict the least recently used entry
    // (`two`), never break the quota: 900 + 1000 + 1100 is exactly the
    // quota, with `two` out.
    rig.cache.get(&four_digest).await.expect("four");

    let (_, reserved) = rig.cache.the_entries();
    assert!(
        reserved <= 3000,
        "the reserve must stay under the byte quota: {reserved}"
    );

    // The evicted entry is cold: reading it pays the source again
    // (five reads: one, two, three, four, and the evicted two).
    rig.cache.get(&two_digest).await.expect("two is cold now");
    assert_eq!(rig.source.the_verified_reads(), 5);

    // The recent entries stayed hot: no further backend reads.
    rig.cache.get(&one_digest).await.expect("one stays hot");
    rig.cache.get(&four_digest).await.expect("four stays hot");
    assert_eq!(rig.source.the_verified_reads(), 5);
}

#[tokio::test]
async fn concurrent_large_sessions_reserve_before_staging() {
    let quota = 512 * 1024;
    let rig = the_rig_with(|cache| HotCacheConfig {
        max_bytes: quota,
        max_entries: 4,
        ..HotCacheConfig::over(cache)
    })
    .await;
    let first_bytes = the_content_of(quota as usize);
    let second_bytes: Vec<u8> = first_bytes
        .iter()
        .map(|byte| byte.wrapping_add(1))
        .collect();
    let first_digest = the_source_holds(&rig.source, &first_bytes).await;
    let second_digest = the_source_holds(&rig.source, &second_bytes).await;

    let mut first = rig
        .cache
        .open_read(&first_digest, ReadRequest::default())
        .await
        .expect("the first session");
    let mut second = rig
        .cache
        .open_read(&second_digest, ReadRequest::default())
        .await
        .expect("the second session");

    let staging = rig._cache_dir.path().join("tmp");
    let staging_files = std::fs::read_dir(staging)
        .expect("the staging directory")
        .count();
    assert_eq!(staging_files, 1, "only the reserved admission stages bytes");

    for (session, expected) in [(&mut first, first_bytes), (&mut second, second_bytes)] {
        let mut served = Vec::new();
        while let Some(chunk) = session.next_chunk().await.expect("the chunk") {
            served.extend_from_slice(&chunk);
        }
        assert_eq!(served, expected);
    }

    let (entries, reserved) = rig.cache.the_entries();
    assert_eq!(entries, 1);
    assert_eq!(reserved, quota);
}

#[tokio::test]
async fn concurrent_misses_of_same_large_object_stage_once_and_then_hit_cache() {
    let size = 512 * 1024;
    let quota = 2 * 1024 * 1024;
    let rig = the_rig_with(|cache| HotCacheConfig {
        max_bytes: quota,
        max_entries: 4,
        ..HotCacheConfig::over(cache)
    })
    .await;
    let bytes = the_content_of(size);
    let digest = the_source_holds(&rig.source, &bytes).await;

    let mut first = rig
        .cache
        .open_read(&digest, ReadRequest::default())
        .await
        .expect("first concurrent miss");
    let mut second = rig
        .cache
        .open_read(&digest, ReadRequest::default())
        .await
        .expect("second concurrent miss");

    // Even when quota could hold multiple copies, concurrent misses of the
    // same digest create only a single staging file.
    let staging = rig._cache_dir.path().join("tmp");
    let staging_files = std::fs::read_dir(staging)
        .expect("staging directory")
        .count();
    assert_eq!(
        staging_files, 1,
        "concurrent misses of the same large digest must create only one staging file"
    );

    let mut first_served = Vec::with_capacity(size);
    let mut second_served = Vec::with_capacity(size);
    loop {
        let a = first.next_chunk().await.expect("first chunk");
        let b = second.next_chunk().await.expect("second chunk");
        if let Some(chunk) = a.as_ref() {
            first_served.extend_from_slice(chunk);
        }
        if let Some(chunk) = b.as_ref() {
            second_served.extend_from_slice(chunk);
        }
        if a.is_none() && b.is_none() {
            break;
        }
    }
    assert_eq!(first_served, bytes);
    assert_eq!(second_served, bytes);
    assert_eq!(rig.source.the_session_opens(), 2);
    assert_eq!(rig.cache.the_entries(), (1, size as u64));
    assert!(rig.cache.the_cache_is_clean());

    // Subsequent reads hit the cache without touching the origin.
    let mut third = rig
        .cache
        .open_read(&digest, ReadRequest::default())
        .await
        .expect("cached read session");
    let mut third_served = Vec::with_capacity(size);
    while let Some(chunk) = third.next_chunk().await.expect("cached chunk") {
        third_served.extend_from_slice(&chunk);
    }
    assert_eq!(third_served, bytes);
    assert_eq!(
        rig.source.the_session_opens(),
        2,
        "subsequent open_read must hit cache"
    );
    assert_eq!(rig.cache.get(&digest).await.expect("cached get"), bytes);
    assert_eq!(
        rig.source.the_verified_reads(),
        0,
        "subsequent get must hit cache"
    );
}

#[tokio::test]
async fn an_open_cached_reader_keeps_its_quota_until_close() {
    let size = 64 * 1024;
    let rig = the_rig_with(|cache| HotCacheConfig {
        max_bytes: size as u64,
        max_entries: 2,
        ..HotCacheConfig::over(cache)
    })
    .await;
    let first_bytes = the_content_of(size);
    let second_bytes = first_bytes
        .iter()
        .map(|byte| byte.wrapping_add(1))
        .collect::<Vec<_>>();
    let first_digest = the_source_holds(&rig.source, &first_bytes).await;
    let second_digest = the_source_holds(&rig.source, &second_bytes).await;
    rig.cache
        .get(&first_digest)
        .await
        .expect("the first object");

    let mut reader = rig
        .cache
        .open_read(&first_digest, ReadRequest::default())
        .await
        .expect("the pinned local reader");
    assert!(
        reader
            .next_chunk()
            .await
            .expect("the first chunk")
            .is_some()
    );
    rig.cache
        .get(&second_digest)
        .await
        .expect("the second object");

    assert_eq!(rig.cache.the_entries(), (1, size as u64));
    assert!(rig.cache.the_entry_path(&first_digest).exists());
    reader.close().await.expect("close the local reader");
    rig.cache
        .get(&second_digest)
        .await
        .expect("the second object after the reader closes");
    assert_eq!(rig.cache.the_entries(), (1, size as u64));
    assert!(rig.cache.the_entry_path(&second_digest).exists());
}

#[tokio::test]
async fn cache_access_does_not_change_the_durable_age() {
    let rig = the_rig().await;
    let bytes = the_content_of(2048);
    let digest = the_source_holds(&rig.source, &bytes).await;

    // Backdate the durable file so its age is clearly separated from recent
    // local cache creation and repeated cache accesses.
    let durable_path = rig.source.the_path_of(&digest);
    let two_minutes_ago = std::time::SystemTime::now() - Duration::from_secs(120);
    std::fs::File::options()
        .write(true)
        .open(&durable_path)
        .expect("open durable blob")
        .set_times(std::fs::FileTimes::new().set_modified(two_minutes_ago))
        .expect("backdate durable blob mtime");

    assert_eq!(rig.cache.get(&digest).await.expect("warming read"), bytes);
    assert_eq!(
        rig.cache.get(&digest).await.expect("second cached read"),
        bytes
    );
    let mut session = rig
        .cache
        .open_read(&digest, ReadRequest::default())
        .await
        .expect("third cached read");
    while session.next_chunk().await.expect("chunk").is_some() {}

    let cached_mtime = std::fs::metadata(rig.cache.the_entry_path(&digest))
        .expect("cached metadata")
        .modified()
        .expect("cached mtime");
    let cached_file_age = std::time::SystemTime::now()
        .duration_since(cached_mtime)
        .unwrap_or(Duration::ZERO);
    assert!(
        cached_file_age < Duration::from_secs(10),
        "cached local file must be recent, got {cached_file_age:?}"
    );

    let source_age = rig
        .source
        .inner
        .age(&digest)
        .await
        .expect("source age")
        .expect("durable age present");
    let cache_age = rig
        .cache
        .age(&digest)
        .await
        .expect("cache age")
        .expect("cache age present");
    assert!(
        cache_age >= Duration::from_secs(100),
        "cache age must reflect durable object age (>= 100s), not recent cache access: {cache_age:?}"
    );
    assert!(
        cache_age >= source_age && cache_age.abs_diff(source_age) < Duration::from_secs(5),
        "cache age ({cache_age:?}) must match durable age ({source_age:?})"
    );
}

// ---------------------------------------------------------------------------
// Singleflight: N concurrent misses of one digest fetch the source ONCE.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn concurrent_misses_of_one_digest_fetch_the_source_once() {
    let rig = the_rig_with(|cache| HotCacheConfig {
        entry_lease: Duration::from_secs(5),
        ..HotCacheConfig::over(cache)
    })
    .await;
    rig.source.the_read_takes_ms.store(150, Ordering::SeqCst);
    let bytes = the_content_of(8192);
    let digest = the_source_holds(&rig.source, &bytes).await;

    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let cache = Arc::clone(&rig.cache);
        let digest = digest.clone();
        let barrier = Arc::clone(&barrier);
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            cache.get(&digest).await.expect("the concurrent read")
        }));
    }
    for task in tasks {
        assert_eq!(task.await.expect("the task"), bytes);
    }
    // The singleflight: the eight misses share ONE fetch.
    assert_eq!(
        rig.source.the_verified_reads(),
        1,
        "concurrent misses of one digest must share one fetch"
    );
}

#[tokio::test]
async fn a_cancelled_singleflight_is_removed_for_the_next_miss() {
    let rig = the_rig().await;
    rig.source.the_read_takes_ms.store(200, Ordering::SeqCst);
    let bytes = the_content_of(4096);
    let digest = the_source_holds(&rig.source, &bytes).await;
    let cache = Arc::clone(&rig.cache);
    let flight_digest = digest.clone();
    let flight = tokio::spawn(async move { cache.get(&flight_digest).await });

    while rig.source.the_verified_reads() == 0 {
        tokio::task::yield_now().await;
    }
    flight.abort();
    let _ = flight.await;
    rig.source.the_read_takes_ms.store(0, Ordering::SeqCst);

    assert_eq!(rig.cache.get(&digest).await.expect("the retry"), bytes);
    assert_eq!(
        rig.source.the_verified_reads(),
        2,
        "the retry must start a new source read after cancellation"
    );
    assert_eq!(rig.cache.the_entries(), (1, bytes.len() as u64));
}

#[tokio::test]
async fn singleflight_leader_cancellation_lets_queued_waiter_succeed() {
    let rig = the_rig().await;
    rig.source.the_read_takes_ms.store(300, Ordering::SeqCst);
    let bytes = the_content_of(4096);
    let digest = the_source_holds(&rig.source, &bytes).await;

    let leader_cache = Arc::clone(&rig.cache);
    let leader_digest = digest.clone();
    let leader = tokio::spawn(async move { leader_cache.get(&leader_digest).await });

    while rig.source.the_verified_reads() == 0 {
        tokio::task::yield_now().await;
    }

    let waiter_cache = Arc::clone(&rig.cache);
    let waiter_digest = digest.clone();
    let waiter = tokio::spawn(async move { waiter_cache.get(&waiter_digest).await });
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Cancel the leader while the waiter is queued, then let the waiter finish.
    rig.source.the_read_takes_ms.store(0, Ordering::SeqCst);
    leader.abort();
    let _ = leader.await;

    let served = waiter
        .await
        .expect("waiter task")
        .expect("queued waiter must recover cleanly when leader cancels");
    assert_eq!(served, bytes);
    assert_eq!(rig.source.the_verified_reads(), 2);
    assert_eq!(rig.cache.the_entries(), (1, bytes.len() as u64));

    // A subsequent read hits cache.
    assert_eq!(rig.cache.get(&digest).await.expect("warm hit"), bytes);
    assert_eq!(rig.source.the_verified_reads(), 2);
}

#[tokio::test]
async fn uncacheable_singleflight_under_zero_lease_observes_origin_deletion() {
    let rig = the_rig_with(|cache| HotCacheConfig {
        max_bytes: 512,
        max_entries: 4,
        entry_lease: Duration::ZERO,
        ..HotCacheConfig::over(cache)
    })
    .await;
    let bytes = the_content_of(2048);
    let digest = the_source_holds(&rig.source, &bytes).await;

    let served = rig
        .cache
        .get(&digest)
        .await
        .expect("initial uncacheable read");
    assert_eq!(served, bytes);
    assert_eq!(rig.source.the_verified_reads(), 1);
    assert_eq!(rig.cache.the_entries(), (0, 0));

    // Delete the uncacheable object at origin: the next read must hit origin
    // and observe NotFound rather than rejoining a completed flight.
    std::fs::remove_file(rig.source.the_path_of(&digest)).expect("delete origin blob");
    assert!(matches!(
        rig.cache.get(&digest).await,
        Err(BlobError::NotFound)
    ));
    assert_eq!(rig.source.the_verified_reads(), 2);
}

// ---------------------------------------------------------------------------
// Cancellation (AC#2): a cancelled pull-through leaves no partial entry.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_cancelled_pull_through_leaves_no_partial_entry() {
    let rig = the_rig().await;
    let bytes = the_content_of(4 * 64 * 1024);
    let digest = the_source_holds(&rig.source, &bytes).await;

    // The miss opens a pull-through session; the caller abandons it
    // after one chunk (the cancellation shape of a cut HTTP response).
    {
        let mut session = rig
            .cache
            .open_read(&digest, ReadRequest::default())
            .await
            .expect("the pull-through session");
        let chunk = session.next_chunk().await.expect("the first chunk");
        assert!(chunk.is_some());
        // Drop: cancelled, not exhausted.
    }

    // No partial entry, no reservation, no temp left behind.
    let (entries, reserved) = rig.cache.the_entries();
    assert_eq!(
        (entries, reserved),
        (0, 0),
        "a cancelled admission publishes nothing"
    );
    assert!(
        rig.cache.the_cache_is_clean(),
        "no temp files survive a cancellation"
    );

    // The cache never served a guess: the next full read is a miss that
    // fetches, verifies and publishes the whole.
    let served = rig
        .cache
        .get(&digest)
        .await
        .expect("the read after the cancellation");
    assert_eq!(served, bytes);
    let (entries, reserved) = rig.cache.the_entries();
    assert_eq!(entries, 1);
    assert_eq!(reserved, bytes.len() as u64);
}

// ---------------------------------------------------------------------------
// Loss of the cache is cold, never an error (the cache is not an
// authority of data).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn losing_the_cache_directory_is_cold_not_an_error() {
    let rig = the_rig().await;
    let bytes = the_content_of(2048);
    let digest = the_source_holds(&rig.source, &bytes).await;
    let warmed = rig.cache.get(&digest).await.expect("the warming read");
    assert_eq!(warmed, bytes);

    // The ephemeral disk is lost wholesale: every entry file vanishes.
    let entry_path = rig.cache.the_entry_path(&digest);
    std::fs::remove_file(&entry_path).expect("the entry file is lost");

    // The read is cold — the source answers — not an error, and the
    // cache re-admits the content through the verified path.
    let served = rig.cache.get(&digest).await.expect("the cold read");
    assert_eq!(served, bytes);
    assert_eq!(rig.source.the_verified_reads(), 2);
    let (entries, reserved) = rig.cache.the_entries();
    assert_eq!(entries, 1);
    assert_eq!(reserved, bytes.len() as u64);
}

// ---------------------------------------------------------------------------
// The large route: pull-through on the first read, a hit on the second.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_large_route_pulls_through_and_then_hits() {
    let rig = the_rig().await;
    let bytes = the_content_of(2 * 64 * 1024);
    let digest = the_source_holds(&rig.source, &bytes).await;

    let mut session = rig
        .cache
        .open_read(&digest, ReadRequest::default())
        .await
        .expect("the first session");
    let mut served = Vec::new();
    while let Some(chunk) = session.next_chunk().await.expect("the chunk") {
        served.extend_from_slice(&chunk);
    }
    assert_eq!(served, bytes);
    assert_eq!(rig.source.the_session_opens(), 1);
    let (entries, reserved) = rig.cache.the_entries();
    assert_eq!(entries, 1);
    assert_eq!(reserved, bytes.len() as u64);

    // The second streaming read is served from the cache: the source
    // opens no session.
    let mut second = rig
        .cache
        .open_read(&digest, ReadRequest::default())
        .await
        .expect("the second session");
    let mut again = Vec::new();
    while let Some(chunk) = second.next_chunk().await.expect("the chunk") {
        again.extend_from_slice(&chunk);
    }
    assert_eq!(again, bytes);
    assert_eq!(
        rig.source.the_session_opens(),
        1,
        "the second streaming read must be served locally"
    );
}

// ---------------------------------------------------------------------------
// Ranges of cached content are served locally, with the store's own
// range verdicts.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_range_of_cached_content_is_served_without_the_backend() {
    let rig = the_rig().await;
    let bytes = the_content_of(4096);
    let digest = the_source_holds(&rig.source, &bytes).await;
    rig.cache.get(&digest).await.expect("the warming read");

    let window = rig
        .cache
        .read_range(&digest, 100, 500)
        .await
        .expect("the range of cached content");
    assert_eq!(window, bytes[100..600]);
    assert_eq!(
        rig.source.the_range_reads(),
        0,
        "a range of cached content must not reach the source"
    );

    // A range that does not exist is the store's own verdict, taken
    // from the local metadata, not a backend trip.
    let past = rig.cache.read_range(&digest, 4000, 1000).await;
    assert!(matches!(past, Err(BlobError::LengthMismatch { .. })));
    assert_eq!(rig.source.the_range_reads(), 0);
}

#[tokio::test]
async fn a_corrupt_cached_range_falls_back_to_the_source() {
    let rig = the_rig().await;
    let bytes = the_content_of(4096);
    let digest = the_source_holds(&rig.source, &bytes).await;
    rig.cache.get(&digest).await.expect("the warming read");
    std::fs::write(rig.cache.the_entry_path(&digest), vec![0; bytes.len()])
        .expect("corrupt the local copy");

    let window = rig
        .cache
        .read_range(&digest, 100, 500)
        .await
        .expect("the source range after corruption");
    assert_eq!(window, bytes[100..600]);
    assert_eq!(rig.source.the_range_reads(), 1);
    assert_eq!(rig.cache.the_entries(), (0, 0));
}

#[tokio::test]
async fn healthy_cached_open_read_range_saves_backend_and_keeps_entry() {
    let rig = the_rig().await;
    let bytes = the_content_of(8192);
    let digest = the_source_holds(&rig.source, &bytes).await;
    assert_eq!(rig.cache.get(&digest).await.expect("warming read"), bytes);
    assert_eq!(rig.source.the_verified_reads(), 1);
    assert_eq!(rig.source.the_session_opens(), 0);
    assert_eq!(rig.source.the_range_reads(), 0);

    // Serve a healthy range via open_read from the local cache.
    let mut range_session = rig
        .cache
        .open_read(&digest, ReadRequest::the_range(256, 1024))
        .await
        .expect("cached range session");
    let mut window = Vec::new();
    while let Some(chunk) = range_session.next_chunk().await.expect("range chunk") {
        window.extend_from_slice(&chunk);
    }
    assert_eq!(window, bytes[256..1280]);
    assert_eq!(
        rig.source.the_session_opens(),
        0,
        "healthy cached range open_read must not open origin"
    );
    assert_eq!(rig.source.the_range_reads(), 0);
    assert_eq!(rig.source.the_verified_reads(), 1);
    assert_eq!(
        rig.cache.the_entries(),
        (1, bytes.len() as u64),
        "healthy range read must not evict the cached entry"
    );

    // Invalid range and length mismatch verdicts are answered locally without
    // falling through to origin or evicting the entry.
    for invalid in [
        ReadRequest::the_range(8000, 1000),
        ReadRequest {
            expected_length: Some(100),
            ..ReadRequest::default()
        },
    ] {
        assert!(matches!(
            rig.cache.open_read(&digest, invalid).await,
            Err(BlobError::LengthMismatch { .. })
        ));
    }
    assert_eq!(
        rig.source.the_session_opens(),
        0,
        "length mismatch on a fresh cached entry must not fall through to origin"
    );
    assert_eq!(rig.cache.the_entries(), (1, bytes.len() as u64));

    // Subsequent whole reads still hit the cache.
    let mut whole_session = rig
        .cache
        .open_read(&digest, ReadRequest::default())
        .await
        .expect("subsequent cached open_read");
    let mut served = Vec::new();
    while let Some(chunk) = whole_session.next_chunk().await.expect("whole chunk") {
        served.extend_from_slice(&chunk);
    }
    assert_eq!(served, bytes);
    assert_eq!(rig.cache.get(&digest).await.expect("subsequent get"), bytes);
    assert_eq!(rig.source.the_session_opens(), 0);
    assert_eq!(rig.source.the_verified_reads(), 1);
}

// ---------------------------------------------------------------------------
// What is NEVER cached: unverified reads and the write route.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unverified_reads_are_never_admitted() {
    let rig = the_rig().await;
    let bytes = the_content_of(1024);
    let digest = the_source_holds(&rig.source, &bytes).await;

    // A `Trust` read checks nothing: caching what was not verified would
    // be caching a guess.
    let trust = rig
        .cache
        .get_with(&digest, ReadPolicy::Trust)
        .await
        .expect("the unverified read");
    assert_eq!(trust, bytes);
    // The pass-through really reached the source, and it admitted
    // nothing.
    assert_eq!(rig.source.the_unverified_reads(), 1);
    let (entries, _) = rig.cache.the_entries();
    assert_eq!(entries, 0, "an unverified read admits nothing");

    // The verified read afterwards is a miss that admits.
    let verified = rig.cache.get(&digest).await.expect("the verified read");
    assert_eq!(verified, bytes);
    let (entries, reserved) = rig.cache.the_entries();
    assert_eq!(entries, 1);
    assert_eq!(reserved, bytes.len() as u64);
}

#[tokio::test]
async fn the_write_route_is_never_cached() {
    let rig = the_rig().await;
    let bytes = the_content_of(1536);

    // A write through the decorator lands in the durable source and
    // admits NOTHING: the cache is read-through, the write path keeps
    // its own verdicts.
    let digest = rig.cache.put(&bytes).await.expect("the write");
    let (entries, reserved) = rig.cache.the_entries();
    assert_eq!((entries, reserved), (0, 0));

    // The durable store really has it (asked past the counter: this
    // assert is about durability, not about the read accounting).
    let durable = rig
        .source
        .inner
        .get(&digest)
        .await
        .expect("the durable bytes");
    assert_eq!(durable, bytes);

    // And the first read is the ordinary verified miss.
    let served = rig.cache.get(&digest).await.expect("the first read");
    assert_eq!(served, bytes);
    assert_eq!(rig.source.the_verified_reads(), 1);
}

// ---------------------------------------------------------------------------
// Existing entries survive a restart, while unowned temporaries remain
// untouched until their ownership can be established.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_boot_reindexes_entries_without_deleting_unowned_temps() {
    let source_dir = TempDir::new().expect("the source directory");
    let cache_dir = TempDir::new().expect("the cache directory");
    let source =
        CountingSource::over(FileBlobStore::new(source_dir.path()).expect("the source store"));
    let config_of = |root: std::path::PathBuf| HotCacheConfig::over(root);
    let first_root = cache_dir.path().to_path_buf();
    let cache = HotBlobCache::open(
        Arc::clone(&source) as Arc<dyn BlobStore>,
        config_of(first_root.clone()),
    )
    .expect("the first cache");

    let bytes = the_content_of(2048);
    let digest = cache.put(&bytes).await.expect("the durable write");
    let warmed = cache.get(&digest).await.expect("the warming read");
    assert_eq!(warmed, bytes);
    drop(cache);

    // Age alone cannot prove that a temporary is no longer in use.
    let temp_dir = first_root.join("tmp");
    std::fs::create_dir_all(&temp_dir).expect("the temp directory");
    let stale = temp_dir.join("abandoned.part");
    std::fs::write(&stale, b"half written").expect("the stale temp");
    let file = std::fs::File::options()
        .write(true)
        .open(&stale)
        .expect("the stale temp");
    let two_hours_ago = std::time::SystemTime::now() - Duration::from_secs(7200);
    file.set_times(std::fs::FileTimes::new().set_modified(two_hours_ago))
        .expect("the old date");

    // The warm entry is re-indexed without deleting the temporary.
    let reopened = HotBlobCache::open(
        Arc::clone(&source) as Arc<dyn BlobStore>,
        config_of(first_root.clone()),
    )
    .expect("the reopened cache");
    let (entries, reserved) = reopened.the_entries();
    assert_eq!(entries, 1, "what survived the restart is re-indexed");
    assert_eq!(reserved, bytes.len() as u64);
    assert!(stale.exists(), "age does not establish ownership");

    // The re-indexed entry serves: the warm restart does not pay the
    // source again within the lease.
    let served = reopened.get(&digest).await.expect("the warm read");
    assert_eq!(served, bytes);
    assert_eq!(source.the_verified_reads(), 1);
}

// ---------------------------------------------------------------------------
// One queue of misses stays orderly: the misses of a digest the source
// does NOT have all see the same NotFound, and none of them is cached
// as a negative that outlives the truth.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn misses_of_missing_content_stay_cold_and_orderly() {
    let rig = the_rig().await;
    let bytes = the_content_of(512);
    let digest = ContentDigest::of_bytes(&bytes);
    for _ in 0..3 {
        assert!(matches!(
            rig.cache.get(&digest).await,
            Err(BlobError::NotFound)
        ));
    }
    // Three cold misses, three asks: a negative is never cached, so a
    // later arrival of the content is served.
    assert_eq!(rig.source.the_verified_reads(), 3);
    let (entries, _) = rig.cache.the_entries();
    assert_eq!(entries, 0);

    let now_it_exists = rig.source.put(&bytes).await.expect("the content arrives");
    assert_eq!(now_it_exists, digest);
    let served = rig
        .cache
        .get(&digest)
        .await
        .expect("the read after the arrival");
    assert_eq!(served, bytes);
}
