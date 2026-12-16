//! The ownership of a read: what one serving may hold, and when.
//!
//! The strict read admits its reservations from the data-plane budget
//! and answers bytes only after the digest and the length of exactly
//! what is about to be served have been checked. These tests hold the
//! other half of that promise: the read itself never holds **more** than
//! what it admitted, on any route and against any source -- a source
//! that serves more bytes than its own metadata declares is refused
//! mid-flight, before the excess is ever held or written, and a refused
//! read leaves nothing behind.
//!
//! The source of truth is a deterministic double: its metadata declares
//! one length, its body carries another, and it counts both the
//! whole-body materializations and every byte its session served. The
//! oracle is a number: a bounded read never asks for the whole body and
//! never consumes more than one chunk past its declared length.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use hodei_evidence::ContentDigest;
use hodei_hub::blob::{
    BlobError, BlobReadSession, BlobStore, FileBlobStore, ReadPolicy, ReadRequest, ReadSessionInfo,
};
use hodei_hub::verified_read::{
    SpoolRefusal, VerifiedContent, VerifiedLease, VerifiedReadError, VerifiedReadGate,
    VerifiedReader,
};
use tempfile::TempDir;

/// One transport frame, the way the native sessions serve.
const FRAME: usize = 64 * 1024;

/// The honest content of the spool-route tests: three frames and a
/// tail, comfortably above the small limit the tests use.
fn the_spooled_content() -> Vec<u8> {
    (0u8..=255).cycle().take(3 * FRAME + 123).collect()
}

/// A source whose metadata and whose body disagree: the metadata
/// declares `declared` bytes, the body holds `actual` bytes, and the
/// session serves the body whatever length it was asked to expect --
/// the shape of a source that moved between the metadata and the read.
///
/// The double counts the reads that matter for ownership: the
/// whole-body materializations (`get_with`), the bytes its session
/// served before the read let go of it, and -- when it watches a spool
/// directory -- the largest a spool file on disk had grown by the
/// moment the read let go of the session: that instant is the
/// boundary between a read that checks before it writes and one that
/// writes first and checks after.
struct TheLyingSource {
    inner: FileBlobStore,
    actual: Vec<u8>,
    declared: u64,
    get_withs: AtomicU64,
    emitted: Arc<AtomicU64>,
    spool_watch: Option<std::path::PathBuf>,
    max_spool_size_seen: Arc<AtomicU64>,
}

impl TheLyingSource {
    fn over(inner: FileBlobStore, declared: u64, actual: Vec<u8>) -> Arc<Self> {
        Self::watching(inner, declared, actual, None)
    }

    fn watching(
        inner: FileBlobStore,
        declared: u64,
        actual: Vec<u8>,
        spool_watch: Option<&Path>,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner,
            actual,
            declared,
            get_withs: AtomicU64::new(0),
            emitted: Arc::new(AtomicU64::new(0)),
            spool_watch: spool_watch.map(|path| path.to_path_buf()),
            max_spool_size_seen: Arc::new(AtomicU64::new(0)),
        })
    }

    fn the_get_withs(&self) -> u64 {
        self.get_withs.load(Ordering::SeqCst)
    }

    fn the_emitted(&self) -> u64 {
        self.emitted.load(Ordering::SeqCst)
    }

    /// The largest a watched spool file had grown by the moment the
    /// read let go of the session.
    fn the_max_spool_size_seen(&self) -> u64 {
        self.max_spool_size_seen.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl BlobStore for TheLyingSource {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        self.inner.get(digest).await
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        self.inner.exists(digest).await
    }

    async fn begin(&self) -> Result<Box<dyn hodei_hub::blob::BlobWriteSession>, BlobError> {
        self.inner.begin().await
    }

    async fn get_with(
        &self,
        _digest: &ContentDigest,
        _policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        // The whole-body materialization: whatever the metadata said,
        // this hands out the whole body.
        self.get_withs.fetch_add(1, Ordering::SeqCst);
        Ok(self.actual.clone())
    }

    async fn length(&self, _digest: &ContentDigest) -> Result<u64, BlobError> {
        Ok(self.declared)
    }

    async fn read_range(
        &self,
        _digest: &ContentDigest,
        _offset: u64,
        _length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        Err(BlobError::Unavailable(
            "the lying source does not serve ranges".to_owned(),
        ))
    }

    async fn open_read(
        &self,
        digest: &ContentDigest,
        _request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        // The lying transport: the expected length is acknowledged and
        // then ignored -- the body is what it is, served frame by frame.
        let body = self.actual.clone();
        Ok(Box::new(TheLyingSession {
            info: ReadSessionInfo {
                digest: digest.clone(),
                total_length: body.len() as u64,
                offset: 0,
                length: body.len() as u64,
            },
            body,
            cursor: 0,
            emitted: Arc::clone(&self.emitted),
            spool_watch: self.spool_watch.clone(),
            max_spool_size_seen: Arc::clone(&self.max_spool_size_seen),
        }))
    }

    async fn verify(&self, _digest: &ContentDigest) -> Result<(), BlobError> {
        Ok(())
    }
}

/// The session of the lying source: it serves the whole body frame by
/// frame and counts what it served, so a test can tell a bounded read
/// (it stops at its declared length) from an unbounded one (it drank
/// the whole body before refusing). When it watches a spool directory,
/// its close takes the measure of the disk: how far a spool file had
/// grown by the instant the read let go of the session -- after the
/// verdict, before the private file is removed.
struct TheLyingSession {
    info: ReadSessionInfo,
    body: Vec<u8>,
    cursor: usize,
    emitted: Arc<AtomicU64>,
    spool_watch: Option<std::path::PathBuf>,
    max_spool_size_seen: Arc<AtomicU64>,
}

#[async_trait::async_trait]
impl BlobReadSession for TheLyingSession {
    fn the_info(&self) -> &ReadSessionInfo {
        &self.info
    }

    async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>, BlobError> {
        if self.cursor >= self.body.len() {
            return Ok(None);
        }
        let end = (self.cursor + FRAME).min(self.body.len());
        let chunk = bytes::Bytes::copy_from_slice(&self.body[self.cursor..end]);
        self.cursor = end;
        self.emitted.fetch_add(chunk.len() as u64, Ordering::SeqCst);
        Ok(Some(chunk))
    }

    fn bytes_read(&self) -> u64 {
        self.cursor as u64
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        // The disk's own measure, at the boundary instant: the largest
        // spool file in the watched place. The append-only file makes
        // this size the maximum ever written by the read.
        if let Some(directory) = &self.spool_watch
            && let Ok(entries) = std::fs::read_dir(directory)
        {
            for entry in entries.flatten() {
                if entry.path().extension().is_some_and(|ext| ext == "spool")
                    && let Ok(metadata) = entry.metadata()
                {
                    self.max_spool_size_seen
                        .fetch_max(metadata.len(), Ordering::SeqCst);
                }
            }
        }
        Ok(())
    }
}

/// A strict reader over the lying source, with its own temporal spool.
fn a_strict_reader(
    store: Arc<TheLyingSource>,
    spool: &TempDir,
    small_limit: u64,
) -> VerifiedReader {
    VerifiedReader::strict(store, None, spool.path(), small_limit)
}

/// The whole-body materialization is not part of the small route: a
/// source that declares one length and carries more is refused
/// mid-flight, and the read never holds the body whole. The oracle is
/// the double's own counters: zero whole-body asks, and a session that
/// was let go within one frame past the declared length.
#[tokio::test]
async fn a_small_read_of_a_lying_source_never_materializes_the_whole_body() {
    let cas = TempDir::new().expect("the cas directory");
    let spool = TempDir::new().expect("the spool directory");
    let declared = (2 * FRAME) as u64;
    let body: Vec<u8> = (0u8..=255).cycle().take(5 * FRAME).collect();
    let source = TheLyingSource::over(
        FileBlobStore::new(cas.path()).expect("the cas store"),
        declared,
        body.clone(),
    );
    let digest = source.put(&body).await.expect("the blob is stored");
    let reader = a_strict_reader(Arc::clone(&source), &spool, 1024 * 1024);

    let answer = reader.the_whole(&digest, Some(declared)).await;
    match answer {
        Err(VerifiedReadError::LengthContradiction { expected, found }) => {
            assert_eq!(
                expected, declared,
                "the contradiction names the declared length"
            );
            assert!(
                found > declared,
                "the contradiction names what the source carried past the declared length"
            );
        }
        other => panic!(
            "a source that carries more than it declared is a contradiction, \
             never bytes and never a client range verdict: {other:?}"
        ),
    }
    assert_eq!(
        source.the_get_withs(),
        0,
        "the small route must not materialize the whole body past its \
         reservation: the read is bounded by the length it admitted, and \
         the body arrived whole"
    );
    assert!(
        source.the_emitted() <= declared + FRAME as u64,
        "the read must let the source go within one frame past the length \
         it admitted: the session served {} bytes for a declared {}",
        source.the_emitted(),
        declared
    );
}

/// The spool route is bounded the same way: a source that serves more
/// than the declared length is refused, and the private spool never
/// grows past the length the reservation named -- measured on the DISK
/// at the instant the read lets the session go, not only in the bytes
/// the session emitted. The refused read leaves no spool behind.
#[tokio::test]
async fn a_spooled_read_of_a_lying_source_never_writes_past_its_reservation() {
    let cas = TempDir::new().expect("the cas directory");
    let spool = TempDir::new().expect("the spool directory");
    let declared = (3 * FRAME) as u64;
    let body: Vec<u8> = (0u8..=255).cycle().take(6 * FRAME).collect();
    let source = TheLyingSource::watching(
        FileBlobStore::new(cas.path()).expect("the cas store"),
        declared,
        body.clone(),
        Some(spool.path()),
    );
    let digest = source.put(&body).await.expect("the blob is stored");
    // The small limit sits below the declared length: the spool route
    // carries the read.
    let reader = a_strict_reader(Arc::clone(&source), &spool, FRAME as u64);

    let answer = reader.the_whole(&digest, Some(declared)).await;
    match answer {
        Err(VerifiedReadError::LengthContradiction { expected, found }) => {
            assert_eq!(
                expected, declared,
                "the contradiction names the declared length"
            );
            assert!(
                found > declared,
                "the contradiction names what the source carried past the declared length"
            );
        }
        other => panic!(
            "a source that carries more than it declared is a contradiction, \
             never bytes and never a client range verdict: {other:?}"
        ),
    }
    assert_eq!(
        source.the_get_withs(),
        0,
        "the spool route streams through the session, never through a \
         whole-body materialization"
    );
    assert!(
        source.the_emitted() <= declared + FRAME as u64,
        "the read must stop writing within one frame past the length it \
         admitted: the session served {} bytes for a declared {}",
        source.the_emitted(),
        declared
    );
    // The disk's own verdict: by the moment the read let the session
    // go -- after the verdict, before the private file is removed --
    // the spool on disk held at most the declared length. A read that
    // wrote first and checked after would have put a full frame past
    // the reservation on the disk by this instant.
    assert!(
        source.the_max_spool_size_seen() <= declared,
        "the spool on disk never grows past the length the reservation \
         named: at the close of the session it held {} bytes for a \
         declared {}",
        source.the_max_spool_size_seen(),
        declared
    );
    let leftovers = std::fs::read_dir(spool.path())
        .expect("the spool directory")
        .count();
    assert_eq!(
        leftovers, 0,
        "a refused read left {} spool files behind",
        leftovers
    );
}

/// The serving of a verified spool holds ONE descriptor for its whole
/// transfer: several intervals, one opening. Every chunk comes from
/// the file the verification hashed, the reservation dies when the
/// serving dies, and the private file goes with them.
#[tokio::test]
async fn a_serving_reads_every_chunk_from_one_descriptor() {
    let directory = TempDir::new().expect("the cas directory");
    let store = FileBlobStore::new(directory.path()).expect("the cas store");
    let content = the_spooled_content();
    let digest = store.put(&content).await.expect("the blob is stored");

    let spool_place = TempDir::new().expect("the spool directory");
    let reader = VerifiedReader::strict(Arc::new(store), None, spool_place.path(), FRAME as u64);
    let content = reader
        .the_whole(&digest, Some(the_spooled_content().len() as u64))
        .await
        .expect("the verified spool");
    let VerifiedContent::OnSpool(spool) = content else {
        panic!("the content is above the small limit: the spool carries it")
    };
    let total = spool.the_length();
    let name = spool.the_private_name().to_path_buf();

    let mut serving = spool.the_serving().await.expect("the proved serving");
    let mut collected = Vec::new();
    let mut offset = 0u64;
    while offset < total {
        let wanted = hodei_hub::verified_read::VerifiedSpool::the_chunk_bytes().min(total - offset);
        let bytes = serving
            .the_interval(offset, wanted)
            .await
            .expect("the chunk");
        assert!(
            !bytes.is_empty(),
            "the serving never answers a silent short read"
        );
        offset += bytes.len() as u64;
        collected.extend_from_slice(&bytes);
    }
    assert_eq!(collected, the_spooled_content(), "the bytes are the bytes");
    assert_eq!(
        serving.the_serving_opens(),
        1,
        "the whole serving read from ONE descriptor: the chunks never \
         reopened anything"
    );
    drop(serving);
    assert!(
        !name.exists(),
        "the private file died with the serving that held it"
    );
    assert_eq!(
        std::fs::read_dir(spool_place.path())
            .expect("the spool directory")
            .count(),
        0,
        "no spool file is left behind"
    );
}

/// The serving is measured by its READS, not only by its opening: once
/// the descriptor is open and proved, the verified bytes keep flowing
/// even when the private name disappears under the serving -- a rename
/// cannot touch an open handle. A serving that reopened its name per
/// fragment would find the name gone at the very next chunk and answer
/// a refusal, or bytes nobody verified if another file wore the name.
#[tokio::test]
async fn a_serving_keeps_serving_the_verified_bytes_after_its_name_is_gone() {
    let directory = TempDir::new().expect("the cas directory");
    let store = FileBlobStore::new(directory.path()).expect("the cas store");
    let content = the_spooled_content();
    let digest = store.put(&content).await.expect("the blob is stored");

    let spool_place = TempDir::new().expect("the spool directory");
    let reader = VerifiedReader::strict(Arc::new(store), None, spool_place.path(), FRAME as u64);
    let content = reader
        .the_whole(&digest, Some(the_spooled_content().len() as u64))
        .await
        .expect("the verified spool");
    let VerifiedContent::OnSpool(spool) = content else {
        panic!("the content is above the small limit: the spool carries it")
    };
    let total = spool.the_length();
    let original_name = spool.the_private_name().to_path_buf();
    let renamed_away = original_name
        .parent()
        .expect("the private name has a parent")
        .join("renamed-away.spool");

    let mut serving = spool.the_serving().await.expect("the proved serving");
    // The name disappears under the live serving: the descriptor held
    // is unaffected, and the reads must come from it.
    std::fs::rename(&original_name, &renamed_away).expect("the rename is planted");

    let mut collected = Vec::new();
    let mut offset = 0u64;
    while offset < total {
        let wanted = hodei_hub::verified_read::VerifiedSpool::the_chunk_bytes().min(total - offset);
        let bytes = serving.the_interval(offset, wanted).await.expect(
            "every chunk is read from the held descriptor, with the \
                     private name gone",
        );
        assert!(
            !bytes.is_empty(),
            "the serving never answers a silent short read"
        );
        offset += bytes.len() as u64;
        collected.extend_from_slice(&bytes);
    }
    assert_eq!(
        collected,
        the_spooled_content(),
        "the bytes served after the rename are the verified originals: \
         the reads come from the descriptor the serving proved, never \
         from the name"
    );

    // The end of the serving: the name it remembers is gone, the
    // renamed file is the test's own, and the place ends clean.
    drop(serving);
    std::fs::remove_file(&renamed_away).expect("the renamed file is the test's own");
    assert_eq!(
        std::fs::read_dir(spool_place.path())
            .expect("the spool directory")
            .count(),
        0,
        "no spool file is left behind"
    );
}

/// A name that no longer proves the verified file is a refusal, never
/// bytes: the serving opens the private name once and proves it
/// against the identity the verification wrote -- device, inode, size.
#[tokio::test]
async fn a_serving_refuses_a_name_that_stopped_proving_the_verified_file() {
    let directory = TempDir::new().expect("the cas directory");
    let store = FileBlobStore::new(directory.path()).expect("the cas store");
    let content = the_spooled_content();
    let digest = store.put(&content).await.expect("the blob is stored");

    let spool_place = TempDir::new().expect("the spool directory");
    let reader = VerifiedReader::strict(Arc::new(store), None, spool_place.path(), FRAME as u64);
    let content = reader
        .the_whole(&digest, Some(the_spooled_content().len() as u64))
        .await
        .expect("the verified spool");
    let VerifiedContent::OnSpool(spool) = content else {
        panic!("the content is above the small limit: the spool carries it")
    };
    // The swap: under the spool's own private name, other bytes now
    // live -- the file the verification wrote is not the file the name
    // opens any more.
    std::fs::write(spool.the_private_name(), b"not the verified bytes")
        .expect("the swap is planted");

    let answer = spool.the_serving().await;
    assert!(
        matches!(answer, Err(VerifiedReadError::SpoolWrite(_))),
        "the serving refuses the name it cannot prove: {answer:?}"
    );
    // The refused serving leaves nothing behind.
    assert_eq!(
        std::fs::read_dir(spool_place.path())
            .expect("the spool directory")
            .count(),
        0,
        "the refused serving cleaned the private file"
    );
}

/// The gate of the lease witness: it lends one reservation and counts
/// the moment it is handed back.
struct TheCountingGate {
    live: Arc<AtomicU64>,
    deaths: Arc<AtomicU64>,
}

#[async_trait::async_trait]
impl VerifiedReadGate for TheCountingGate {
    async fn acquire_buffer(&self, _bytes: u64) -> Result<Box<dyn VerifiedLease>, SpoolRefusal> {
        Ok(Box::new(self.the_lease()))
    }

    async fn acquire_spool(&self, _bytes: u64) -> Result<Box<dyn VerifiedLease>, SpoolRefusal> {
        Ok(Box::new(self.the_lease()))
    }
}

impl TheCountingGate {
    /// The lease the gate lends: alive from now, and counted once when
    /// it is handed back.
    fn the_lease(&self) -> TheDyingLease {
        self.live.fetch_add(1, Ordering::SeqCst);
        TheDyingLease {
            live: Arc::clone(&self.live),
            deaths: Arc::clone(&self.deaths),
        }
    }
}

/// The lease of the gate: it counts itself alive while it is held, and
/// counts its own death exactly once.
#[derive(Debug)]
struct TheDyingLease {
    live: Arc<AtomicU64>,
    deaths: Arc<AtomicU64>,
}

impl VerifiedLease for TheDyingLease {}

impl Drop for TheDyingLease {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::SeqCst);
        self.deaths.fetch_add(1, Ordering::SeqCst);
    }
}

/// The reservation of a spool outlives the spool that lent it when a
/// handle of it travels with the bytes, and the retained frame
/// carries a reservation of its own: the handle shares the spool
/// reservation, the frame lease travels inside the returned bytes,
/// and each reservation is handed back exactly once -- when its last
/// holder lets it go, never before.
#[tokio::test]
async fn hsp423_the_spool_reservation_survives_the_spool_that_lent_it() {
    let directory = TempDir::new().expect("the cas directory");
    let store = FileBlobStore::new(directory.path()).expect("the cas store");
    let content = the_spooled_content();
    let digest = store.put(&content).await.expect("the blob is stored");

    let spool_place = TempDir::new().expect("the spool directory");
    let live = Arc::new(AtomicU64::new(0));
    let deaths = Arc::new(AtomicU64::new(0));
    let gate = Arc::new(TheCountingGate {
        live: Arc::clone(&live),
        deaths: Arc::clone(&deaths),
    });
    let reader = VerifiedReader::strict(
        Arc::new(store),
        Some(gate),
        spool_place.path(),
        FRAME as u64,
    );
    let content = reader
        .the_whole(&digest, Some(the_spooled_content().len() as u64))
        .await
        .expect("the verified spool");
    let VerifiedContent::OnSpool(spool) = content else {
        panic!("the content is above the small limit: the spool carries it")
    };

    // The handle of the reservation travels with the bytes that carry
    // it: it shares the ownership of the reservation the spool holds.
    let handle = spool.the_lease_handle();
    let mut serving = spool.the_serving().await.expect("the proved serving");
    let bytes = serving
        .the_interval(0, FRAME as u64)
        .await
        .expect("the chunk of the proved serving");
    assert_eq!(bytes.len(), FRAME, "the serving reads the verified bytes");

    // The spool and its serving are gone; neither reservation is.
    // Two leases live: the handle's share of the spool reservation,
    // and the frame reservation inside the retained bytes. The
    // transport reservation of the verification was already handed
    // back at the handover.
    drop(serving);
    assert_eq!(
        live.load(Ordering::SeqCst),
        2,
        "the spool reservation survives the spool that lent it: the \
         handle still holds its share, and the retained bytes hold \
         the frame reservation"
    );
    assert_eq!(
        deaths.load(Ordering::SeqCst),
        1,
        "only the transport reservation has been handed back"
    );

    drop(handle);
    assert_eq!(
        live.load(Ordering::SeqCst),
        1,
        "the spool reservation dies with the last holder of the \
         handle; the retained bytes still hold the frame reservation"
    );
    assert_eq!(
        deaths.load(Ordering::SeqCst),
        2,
        "the spool reservation is handed back exactly once, after \
         the transport reservation"
    );

    drop(bytes);
    assert_eq!(
        live.load(Ordering::SeqCst),
        0,
        "the frame reservation dies with the retained bytes, its \
         last holder"
    );
    assert_eq!(
        deaths.load(Ordering::SeqCst),
        3,
        "each reservation -- transport, spool and frame -- is handed \
         back exactly once"
    );
}
