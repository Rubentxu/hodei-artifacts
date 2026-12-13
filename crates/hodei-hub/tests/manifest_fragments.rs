//! The per-fragment route over a VIRTUAL content of more than two
//! gigabytes: the limit and the authenticity, without reserving the
//! gigabytes.
//!
//! The laboratory:
//!
//! - the content is GENERATED, never materialized: the store serves a
//!   deterministic pattern out of one period, so an artifact of two
//!   gigabytes costs one period of memory and no disk;
//! - the route's evidence is the real one: the table of block hashes
//!   under the anchor of the full digest, registered with an authority
//!   that is not the store;
//! - the witnesses are a COUNTER (the bytes the source served) and an
//!   ALLOCATOR (the peak extra memory of a marked window), never a
//!   benchmark of a provider.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use hodei_evidence::ContentDigest;
use hodei_hub::blob::{
    BlobError, BlobReadSession, BlobStore, ReadPolicy, ReadRange, ReadRequest, ReadSessionInfo,
};
use hodei_hub::integrity_manifest::{
    InMemoryManifestAuthority, IntegrityManifest, IntegrityManifestError, MANIFEST_VERSION,
    ManifestAuthority, ManifestRecord, seal_registered, the_manifest_sidecar_name,
};
use hodei_hub::verified_manifest::VerifiedManifestSource;
use sha2::{Digest, Sha256};

// ───────────────────────── the counted allocator ─────────────────────────

/// The counting allocator: the deterministic memory witness. The peak
/// extra memory the process holds inside a marked window is what says
/// whether the route holds the object or only a block of it.
struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static BASELINE: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe {
            let pointer = System.alloc(layout);
            if !pointer.is_null() {
                observe_block_allocation(layout.size());
                let current = CURRENT.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
                PEAK.fetch_max(current, Ordering::Relaxed);
            }
            pointer
        }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe {
            if TRACK_BLOCK_ORDER.load(Ordering::SeqCst) && layout.size() == TRACKED_BLOCK {
                LIVE_BLOCK_ALLOCATIONS.fetch_sub(1, Ordering::SeqCst);
            }
            CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
            System.dealloc(pointer, layout)
        }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        unsafe {
            let moved = System.realloc(pointer, layout, new_size);
            if !moved.is_null() {
                if new_size >= layout.size() {
                    let grown = new_size - layout.size();
                    let current = CURRENT.fetch_add(grown, Ordering::Relaxed) + grown;
                    PEAK.fetch_max(current, Ordering::Relaxed);
                } else {
                    CURRENT.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
                }
            }
            moved
        }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Starts the marked window.
fn begin() {
    let current = CURRENT.load(Ordering::Relaxed);
    PEAK.store(current, Ordering::Relaxed);
    BASELINE.store(current, Ordering::Relaxed);
}

/// The highest extra memory the process held inside the window, in bytes.
fn the_peak_extra() -> u64 {
    (PEAK.load(Ordering::Relaxed) - BASELINE.load(Ordering::Relaxed)) as u64
}

/// The memory witness is ONE counter for the whole binary: EVERY test
/// of this binary holds this guard while it runs, so the window the
/// witness measures never overlaps another test's allocations. Without
/// it the number is a race -- the peak of a parallel test lands in the
/// window of the measuring one -- and the assertion becomes a coin
/// toss.
static SEQUENTIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ───────────────────────── the virtual content ─────────────────────────

/// The length of the virtual content: more than two gigabytes.
const THE_SIZE: u64 = 2 * 1024 * 1024 * 1024 + 1024 * 1024;

/// The block size of the sealed evidence.
const THE_BLOCK: u64 = 4 * 1024 * 1024;

/// The period of the generated content: eight blocks.
const THE_PERIOD: usize = (THE_BLOCK * 8) as usize;

/// The bytes the transport hands over at once.
const THE_CHUNK: usize = 256 * 1024;

/// The period of the content: the bytes the content is made of, over and
/// over. One period of memory, and the content is as long as the test
/// wants it to be.
fn the_period() -> &'static [u8] {
    static PERIOD: OnceLock<Vec<u8>> = OnceLock::new();
    PERIOD.get_or_init(|| {
        let mut period = vec![0u8; THE_PERIOD];
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        for word in period.as_chunks_mut::<8>().0 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let mut mixed = state;
            mixed ^= mixed >> 33;
            mixed = mixed.wrapping_mul(0xff51_afd7_ed55_8ccd);
            mixed ^= mixed >> 33;
            word.copy_from_slice(&mixed.to_le_bytes());
        }
        period
    })
}

/// The bytes of the content at `start`, honouring the corruptions the
/// store was told about.
fn the_bytes_at(buffer: &mut [u8], start: u64, corruptions: &[(u64, u8)]) {
    let period = the_period();
    let mut position = start;
    let mut written = 0;
    while written < buffer.len() {
        let index = (position as usize) % THE_PERIOD;
        let take = (THE_PERIOD - index).min(buffer.len() - written);
        buffer[written..written + take].copy_from_slice(&period[index..index + take]);
        written += take;
        position += take as u64;
    }
    // The corruptions are few, and they are applied over the generated
    // bytes.
    for (at, mask) in corruptions {
        if *at >= start && *at < start + buffer.len() as u64 {
            let index = (*at - start) as usize;
            buffer[index] ^= *mask;
        }
    }
}

/// The virtual store: the content is generated, the evidence is held in
/// memory, and the counters say what the route cost.
struct VirtualStore {
    /// The digest of the content.
    digest: ContentDigest,
    /// The length of the content.
    length: u64,
    /// The evidence the store holds.
    sidecars: Mutex<std::collections::BTreeMap<String, Vec<u8>>>,
    /// The bytes the source has served.
    served: Arc<AtomicU64>,
    /// The read sessions opened.
    sessions: Arc<AtomicU64>,
    /// The positions whose byte differs from the generated one.
    corruptions: Mutex<Vec<(u64, u8)>>,
}

impl VirtualStore {
    fn new(digest: ContentDigest, length: u64) -> Self {
        Self {
            digest,
            length,
            sidecars: Mutex::new(std::collections::BTreeMap::new()),
            served: Arc::new(AtomicU64::new(0)),
            sessions: Arc::new(AtomicU64::new(0)),
            corruptions: Mutex::new(Vec::new()),
        }
    }

    /// Corrupts one byte of the content, in place.
    fn corrupt(&self, at: u64) {
        self.corruptions
            .lock()
            .expect("the store is not poisoned")
            .push((at, 0xff));
    }
}

#[async_trait::async_trait]
impl BlobStore for VirtualStore {
    async fn put(&self, _bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        Err(BlobError::Unavailable(
            "the virtual store does not store content".to_owned(),
        ))
    }

    async fn get(&self, _digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        Err(BlobError::Unavailable(
            "the virtual store does not collect content".to_owned(),
        ))
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        Ok(digest == &self.digest)
    }

    async fn begin(&self) -> Result<Box<dyn hodei_hub::blob::BlobWriteSession>, BlobError> {
        Err(BlobError::Unavailable(
            "the virtual store does not write".to_owned(),
        ))
    }

    async fn get_with(
        &self,
        _digest: &ContentDigest,
        _policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        Err(BlobError::Unavailable(
            "the virtual store does not collect content".to_owned(),
        ))
    }

    async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
        if digest != &self.digest {
            return Err(BlobError::NotFound);
        }
        Ok(self.length)
    }

    async fn read_range(
        &self,
        _digest: &ContentDigest,
        _offset: u64,
        _length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        Err(BlobError::Unavailable(
            "the virtual store serves ranges through its sessions".to_owned(),
        ))
    }

    async fn verify(&self, _digest: &ContentDigest) -> Result<(), BlobError> {
        Err(BlobError::Unavailable(
            "the virtual store does not verify whole contents".to_owned(),
        ))
    }

    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        if let Some(expected) = request.expected_length
            && expected != self.length
        {
            return Err(BlobError::LengthMismatch {
                expected,
                found: self.length,
            });
        }
        let (offset, length) = match request.range {
            Some(range) => {
                let available = self.length.saturating_sub(range.offset);
                if range.offset > self.length || range.length > available {
                    return Err(BlobError::LengthMismatch {
                        expected: range.length,
                        found: available,
                    });
                }
                (range.offset, range.length)
            }
            None => (0, self.length),
        };
        self.sessions.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(VirtualSession {
            info: ReadSessionInfo {
                digest: digest.clone(),
                total_length: self.length,
                offset,
                length,
            },
            offset,
            end: offset + length,
            served: 0,
            open: true,
            corruptions: self
                .corruptions
                .lock()
                .expect("the store is not poisoned")
                .clone(),
            counter: Arc::clone(&self.served),
        }))
    }

    async fn put_sidecar(&self, name: &str, bytes: &[u8]) -> Result<(), BlobError> {
        self.sidecars
            .lock()
            .expect("the store is not poisoned")
            .insert(name.to_owned(), bytes.to_vec());
        Ok(())
    }

    async fn get_sidecar(&self, name: &str) -> Result<Option<Vec<u8>>, BlobError> {
        Ok(self
            .sidecars
            .lock()
            .expect("the store is not poisoned")
            .get(name)
            .cloned())
    }
}

/// The read session of the virtual store: it generates the bytes of the
/// interval as they are asked for.
struct VirtualSession {
    info: ReadSessionInfo,
    offset: u64,
    end: u64,
    served: u64,
    open: bool,
    corruptions: Vec<(u64, u8)>,
    counter: Arc<AtomicU64>,
}

#[async_trait::async_trait]
impl BlobReadSession for VirtualSession {
    fn the_info(&self) -> &ReadSessionInfo {
        &self.info
    }

    async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>, BlobError> {
        if !self.open {
            return Err(BlobError::SessionClosed);
        }
        if self.offset >= self.end {
            return Ok(None);
        }
        let wanted = THE_CHUNK.min((self.end - self.offset) as usize);
        let mut buffer = vec![0u8; wanted];
        the_bytes_at(&mut buffer, self.offset, &self.corruptions);
        self.offset += wanted as u64;
        self.served += wanted as u64;
        self.counter.fetch_add(wanted as u64, Ordering::Relaxed);
        Ok(Some(bytes::Bytes::from(buffer)))
    }

    fn bytes_read(&self) -> u64 {
        self.served
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        self.open = false;
        Ok(())
    }
}

// ───────────────────────── the laboratory's helpers ─────────────────────────

/// The hexadecimal of a digest's bytes.
fn the_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The digest of the content and the table of its blocks, computed in
/// ONE pass over the virtual content.
async fn the_digest_and_the_blocks(
    store: &dyn BlobStore,
    length: u64,
    block: u64,
) -> (ContentDigest, Vec<[u8; 32]>) {
    let mut session = store
        .open_read(
            &ContentDigest::sha256("virtual".to_owned()),
            ReadRequest {
                range: None,
                expected_length: Some(length),
            },
        )
        .await
        .expect("the session of the virtual content opens");
    let mut full = Sha256::new();
    let mut block_hasher = Sha256::new();
    let mut hashes: Vec<[u8; 32]> = Vec::new();
    let mut filled: u64 = 0;
    let mut written: u64 = 0;
    while let Some(chunk) = session.next_chunk().await.expect("the content is served") {
        full.update(&chunk);
        let mut start = 0;
        while start < chunk.len() {
            let room = (block - filled).min((chunk.len() - start) as u64) as usize;
            block_hasher.update(&chunk[start..start + room]);
            filled += room as u64;
            start += room;
            if filled == block {
                hashes.push(block_hasher.finalize().into());
                block_hasher = Sha256::new();
                filled = 0;
            }
        }
        written += chunk.len() as u64;
    }
    if filled > 0 {
        hashes.push(block_hasher.finalize().into());
    }
    assert_eq!(written, length, "the content is what it declares");
    (ContentDigest::sha256(the_hex(&full.finalize())), hashes)
}

/// The sealed evidence of the virtual content, computed ONCE and shared
/// by the tests: the digest, the table of block hashes under it, and
/// the canonical bytes the authority registers.
struct TheSealed {
    digest: ContentDigest,
    manifest: IntegrityManifest,
    manifest_digest: ContentDigest,
}

static THE_BIG: tokio::sync::OnceCell<TheSealed> = tokio::sync::OnceCell::const_new();

/// The sealed evidence of the content of more than two gigabytes.
async fn the_big_sealed() -> &'static TheSealed {
    THE_BIG
        .get_or_init(|| async {
            let store = VirtualStore::new(ContentDigest::sha256("virtual".to_owned()), THE_SIZE);
            let (digest, hashes) = the_digest_and_the_blocks(&store, THE_SIZE, THE_BLOCK).await;
            let manifest = IntegrityManifest {
                version: MANIFEST_VERSION,
                // The algorithm tag of version 1 is SHA-256.
                algorithm: 1,
                block_size: THE_BLOCK,
                total_length: THE_SIZE,
                blob_digest: digest.clone(),
                block_hashes: hashes,
            };
            let bytes = manifest.the_bytes();
            TheSealed {
                manifest_digest: ContentDigest::sha256(the_hex(&Sha256::digest(&bytes))),
                digest,
                manifest,
            }
        })
        .await
}

/// The laboratory: a virtual store, the sealed evidence in it, and the
/// authority that holds its registration.
struct TheLaboratory {
    store: Arc<VirtualStore>,
    authority: Arc<InMemoryManifestAuthority>,
    digest: ContentDigest,
    length: u64,
}

impl TheLaboratory {
    /// A laboratory over the shared evidence of the big content.
    async fn big(sealed: &'static TheSealed) -> Self {
        let store = Arc::new(VirtualStore::new(sealed.digest.clone(), THE_SIZE));
        let laboratory = Self {
            store,
            authority: Arc::new(InMemoryManifestAuthority::default()),
            digest: sealed.digest.clone(),
            length: THE_SIZE,
        };
        laboratory.register(sealed).await;
        laboratory
    }

    /// Writes the evidence in the store and registers it in the
    /// authority: the registration is the anchor, and not the store.
    async fn register(&self, sealed: &TheSealed) {
        self.store
            .put_sidecar(
                &the_manifest_sidecar_name(&self.digest),
                &sealed.manifest.the_bytes(),
            )
            .await
            .expect("the evidence is written");
        self.authority
            .register_the_manifest(
                &self.digest,
                ManifestRecord {
                    version: sealed.manifest.version,
                    manifest_digest: sealed.manifest_digest.clone(),
                },
            )
            .await
            .expect("the registration is committed");
    }

    /// The source of the content, over the registered evidence.
    async fn the_source(&self) -> VerifiedManifestSource {
        VerifiedManifestSource::open(
            self.store.clone() as Arc<dyn BlobStore>,
            self.authority.as_ref(),
            &self.digest,
            self.length,
        )
        .await
        .expect("the evidence is authentic")
    }
}

// ───────────────────────── the tests ─────────────────────────

/// The route serves a window of an artifact of more than two gigabytes
/// reading ONLY the blocks the window touches: the source's bytes are
/// bounded by the window plus twice the block size, and the object is
/// never materialized.
#[tokio::test]
async fn a_window_of_an_artifact_over_two_gigabytes_costs_only_its_blocks() {
    let _guard = SEQUENTIAL.lock().await;
    let sealed = the_big_sealed().await;
    let laboratory = TheLaboratory::big(sealed).await;
    let source = laboratory.the_source().await;
    let offset = THE_SIZE / 2;
    let length = 4096u64;
    let before = laboratory.store.served.load(Ordering::Relaxed);
    let sessions_before = laboratory.store.sessions.load(Ordering::Relaxed);
    let mut stream = source
        .the_window(offset, length)
        .await
        .expect("the window opens");
    let mut served = Vec::new();
    while let Some(chunk) = stream.the_next_chunk().await.expect("the window is served") {
        served.extend_from_slice(&chunk);
    }
    let read = laboratory.store.served.load(Ordering::Relaxed) - before;
    assert_eq!(served.len() as u64, length, "the window is served whole");
    let bound = length + 2 * THE_BLOCK;
    assert!(
        read <= bound,
        "the source served {read} bytes for a window of {length}: the bound is {bound}"
    );
    assert!(
        read < THE_SIZE / 100,
        "the source served {read} bytes of an artifact of {THE_SIZE}"
    );
    assert_eq!(
        laboratory.store.sessions.load(Ordering::Relaxed) - sessions_before,
        1,
        "the window touched ONE block, and it cost ONE read"
    );
}

/// The whole content of more than two gigabytes is served with a
/// bounded memory: the peak extra memory of the window is a block, and
/// not the object.
#[tokio::test]
async fn the_whole_content_of_more_than_two_gigabytes_is_served_with_bounded_memory() {
    let _guard = SEQUENTIAL.lock().await;
    let sealed = the_big_sealed().await;
    let laboratory = TheLaboratory::big(sealed).await;
    let source = laboratory.the_source().await;
    let mut stream = source.the_whole().await.expect("the content opens");
    begin();
    let mut served = 0u64;
    let mut blocks = 0u64;
    let mut peak_chunk = 0u64;
    while let Some(block) = stream
        .the_next_block()
        .await
        .expect("the content is served")
    {
        served += block.len() as u64;
        blocks += 1;
        peak_chunk = peak_chunk.max(block.len() as u64);
    }
    let peak = the_peak_extra();
    assert_eq!(served, THE_SIZE, "the whole content is served");
    assert_eq!(
        blocks,
        THE_SIZE.div_ceil(THE_BLOCK),
        "every block is served"
    );
    assert!(
        peak_chunk <= THE_BLOCK,
        "the stream holds one block of {THE_BLOCK} bytes at a time"
    );
    assert!(
        peak <= 4 * THE_BLOCK,
        "the peak extra memory was {peak} bytes for an artifact of {THE_SIZE}"
    );
    println!("served={served} blocks={blocks} peak_extra={peak} block={THE_BLOCK}");
}

/// A block changed TOGETHER with its hash in the table is a refusal:
/// the evidence no longer is the bytes the authority registered, and
/// the refusal comes before a byte of the content is read.
#[tokio::test]
async fn a_block_changed_with_its_hash_is_refused_before_any_byte_is_served() {
    let _guard = SEQUENTIAL.lock().await;
    let sealed = the_big_sealed().await;
    let laboratory = TheLaboratory::big(sealed).await;
    // The attacker changes one byte of the content AND the hash the
    // table declares for its block.
    let corrupted_at = THE_BLOCK + 17;
    laboratory.store.corrupt(corrupted_at);
    let mut manifest_bytes = sealed.manifest.the_bytes();
    let corrupted_block = the_block_hash_at(&laboratory, corrupted_at).await;
    let entry = 62 + (corrupted_at / THE_BLOCK) as usize * 32;
    manifest_bytes[entry..entry + 32].copy_from_slice(&corrupted_block);
    laboratory
        .store
        .put_sidecar(
            &the_manifest_sidecar_name(&laboratory.digest),
            &manifest_bytes,
        )
        .await
        .expect("the forged evidence is written");
    let before = laboratory.store.served.load(Ordering::Relaxed);
    let source = VerifiedManifestSource::open(
        laboratory.store.clone() as Arc<dyn BlobStore>,
        laboratory.authority.as_ref(),
        &laboratory.digest,
        laboratory.length,
    )
    .await;
    match source {
        Err(IntegrityManifestError::Unauthenticated { .. }) => {}
        Err(other) => panic!("the forged evidence is refused as unauthenticated: {other}"),
        Ok(_) => panic!("the forged evidence was accepted"),
    }
    assert_eq!(
        laboratory.store.served.load(Ordering::Relaxed),
        before,
        "the refusal came before a byte of the content was read"
    );
}

/// A block changed WITHOUT its hash is a refusal too, and it comes
/// before the affected block's bytes are handed out.
#[tokio::test]
async fn a_block_changed_without_its_hash_is_refused_before_its_bytes_are_served() {
    let _guard = SEQUENTIAL.lock().await;
    let sealed = the_big_sealed().await;
    let laboratory = TheLaboratory::big(sealed).await;
    let corrupted_at = THE_BLOCK + 17;
    laboratory.store.corrupt(corrupted_at);
    let source = laboratory.the_source().await;
    let mut stream = source
        .the_window(corrupted_at - 8, 64)
        .await
        .expect("the window opens");
    let mut served = 0u64;
    let verdict = loop {
        match stream.the_next_chunk().await {
            Ok(Some(chunk)) => served += chunk.len() as u64,
            Ok(None) => panic!("the corrupted content was served"),
            Err(error) => break error,
        }
    };
    assert_eq!(
        verdict,
        IntegrityManifestError::BlockCorrupted { index: 1 },
        "the block that does not check is the refusal"
    );
    assert_eq!(
        served, 0,
        "the bytes of the corrupted block were never handed out"
    );
}

/// The seal writes the evidence only after the full hash and the length
/// check, and the registration is what makes it readable.
#[tokio::test]
async fn the_sealed_evidence_is_readable_only_through_its_registration() {
    let _guard = SEQUENTIAL.lock().await;
    let length = 1024 * 1024u64;
    let block = 64 * 1024u64;
    let probe = VirtualStore::new(ContentDigest::sha256("virtual".to_owned()), length);
    let (digest, _) = the_digest_and_the_blocks(&probe, length, block).await;
    let store = Arc::new(VirtualStore::new(digest.clone(), length));
    let authority = Arc::new(InMemoryManifestAuthority::default());
    let manifest = seal_registered(store.as_ref(), authority.as_ref(), &digest, length, block)
        .await
        .expect("the evidence is sealed");
    assert_eq!(
        manifest.block_hashes.len(),
        16,
        "the table names every block"
    );
    let source = VerifiedManifestSource::open(
        store.clone() as Arc<dyn BlobStore>,
        authority.as_ref(),
        &digest,
        length,
    )
    .await
    .expect("the evidence is authentic");
    let mut stream = source.the_whole().await.expect("the content opens");
    let mut served = 0u64;
    while let Some(block) = stream
        .the_next_block()
        .await
        .expect("the content is served")
    {
        served += block.len() as u64;
    }
    assert_eq!(served, length, "the whole content is served");
}

/// Without a registration there is no evidence: the read is the
/// conservative strict route's signal, never a degraded serve.
#[tokio::test]
async fn without_a_registration_there_is_no_evidence() {
    let _guard = SEQUENTIAL.lock().await;
    let sealed = the_big_sealed().await;
    let laboratory = TheLaboratory::big(sealed).await;
    let empty = InMemoryManifestAuthority::default();
    let verdict = VerifiedManifestSource::open(
        laboratory.store.clone() as Arc<dyn BlobStore>,
        &empty,
        &laboratory.digest,
        laboratory.length,
    )
    .await;
    assert_eq!(verdict.err(), Some(IntegrityManifestError::Absent));
}

/// The hash of the block that holds a position, with the corruption the
/// store was told about.
async fn the_block_hash_at(laboratory: &TheLaboratory, at: u64) -> [u8; 32] {
    let index = at / THE_BLOCK;
    let start = index * THE_BLOCK;
    let mut session = laboratory
        .store
        .open_read(
            &laboratory.digest,
            ReadRequest {
                range: Some(ReadRange {
                    offset: start,
                    length: THE_BLOCK,
                }),
                expected_length: Some(laboratory.length),
            },
        )
        .await
        .expect("the session of the virtual content opens");
    let mut hasher = Sha256::new();
    while let Some(chunk) = session.next_chunk().await.expect("the content is served") {
        hasher.update(&chunk);
    }
    hasher.finalize().into()
}

// These probes observe actual allocator calls, not just frame lengths. The
// sequential guard isolates the size-specific witness from unrelated tests.
const TRACKED_BLOCK: usize = 80 * 1024;
static TRACK_BLOCK_ORDER: AtomicBool = AtomicBool::new(false);
static LIVE_BLOCK_ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static LIVE_BLOCK_RESERVATIONS: AtomicUsize = AtomicUsize::new(0);
static BLOCK_ORDER_BROKEN: AtomicBool = AtomicBool::new(false);

fn observe_block_allocation(size: usize) {
    if TRACK_BLOCK_ORDER.load(Ordering::SeqCst) && size == TRACKED_BLOCK {
        let live = LIVE_BLOCK_ALLOCATIONS.fetch_add(1, Ordering::SeqCst) + 1;
        if live > LIVE_BLOCK_RESERVATIONS.load(Ordering::SeqCst) {
            BLOCK_ORDER_BROKEN.store(true, Ordering::SeqCst);
        }
    }
}

#[derive(Debug)]
struct MemoryGate {
    used: Arc<AtomicUsize>,
    peak: AtomicUsize,
    ceiling: usize,
}

#[derive(Debug)]
struct MemoryLease {
    used: Arc<AtomicUsize>,
    bytes: usize,
}

impl Drop for MemoryLease {
    fn drop(&mut self) {
        if TRACK_BLOCK_ORDER.load(Ordering::SeqCst) && self.bytes == TRACKED_BLOCK {
            let remaining = LIVE_BLOCK_RESERVATIONS.fetch_sub(1, Ordering::SeqCst) - 1;
            if LIVE_BLOCK_ALLOCATIONS.load(Ordering::SeqCst) > remaining {
                BLOCK_ORDER_BROKEN.store(true, Ordering::SeqCst);
            }
        }
        self.used.fetch_sub(self.bytes, Ordering::SeqCst);
    }
}

impl hodei_hub::verified_read::VerifiedLease for MemoryLease {}

#[async_trait::async_trait]
impl hodei_hub::verified_read::VerifiedReadGate for MemoryGate {
    async fn acquire_buffer(
        &self,
        bytes: u64,
    ) -> Result<
        Box<dyn hodei_hub::verified_read::VerifiedLease>,
        hodei_hub::verified_read::SpoolRefusal,
    > {
        use hodei_hub::verified_read::SpoolRefusal;
        let bytes = usize::try_from(bytes).map_err(|_| SpoolRefusal::Exceeds)?;
        if bytes > self.ceiling {
            return Err(SpoolRefusal::Exceeds);
        }
        let mut old = self.used.load(Ordering::SeqCst);
        loop {
            let Some(next) = old.checked_add(bytes).filter(|sum| *sum <= self.ceiling) else {
                return Err(SpoolRefusal::Saturated {
                    retry_after_secs: None,
                });
            };
            match self
                .used
                .compare_exchange_weak(old, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => break,
                Err(actual) => old = actual,
            }
        }
        self.peak.fetch_max(old + bytes, Ordering::SeqCst);
        if TRACK_BLOCK_ORDER.load(Ordering::SeqCst) && bytes == TRACKED_BLOCK {
            LIVE_BLOCK_RESERVATIONS.fetch_add(1, Ordering::SeqCst);
        }
        Ok(Box::new(MemoryLease {
            used: self.used.clone(),
            bytes,
        }))
    }

    async fn acquire_spool(
        &self,
        _: u64,
    ) -> Result<
        Box<dyn hodei_hub::verified_read::VerifiedLease>,
        hodei_hub::verified_read::SpoolRefusal,
    > {
        panic!("the fragment route must not reserve a spool")
    }
}

#[derive(Default)]
struct BlockingRead {
    released: Mutex<bool>,
    resume: std::sync::Condvar,
    retained: AtomicUsize,
    entered: AtomicUsize,
    allocated_without_reservation: AtomicBool,
}

impl BlockingRead {
    fn wait(&self, bytes: usize) {
        self.retained.store(bytes, Ordering::SeqCst);
        self.entered.store(1, Ordering::SeqCst);
        let mut released = self.released.lock().unwrap();
        while !*released {
            released = self.resume.wait(released).unwrap();
        }
        self.retained.store(0, Ordering::SeqCst);
    }

    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.resume.notify_all();
    }
}

// Always unblock our own worker if an assertion fails, before runtime teardown.
struct ReleaseWorker(Arc<BlockingRead>);
impl Drop for ReleaseWorker {
    fn drop(&mut self) {
        self.0.release();
    }
}

struct ObservedSession {
    inner: Box<dyn BlobReadSession>,
    pause_read: Arc<AtomicBool>,
    fail_read: Arc<AtomicBool>,
    worker: Arc<BlockingRead>,
}

#[async_trait::async_trait]
impl BlobReadSession for ObservedSession {
    fn the_info(&self) -> &ReadSessionInfo {
        self.inner.the_info()
    }
    fn read_origin(&self) -> hodei_hub::blob::ReadOrigin {
        self.inner.read_origin()
    }
    async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>, BlobError> {
        let chunk = self.inner.next_chunk().await?;
        if self.pause_read.load(Ordering::SeqCst) {
            let worker = self.worker.clone();
            // Exactly the cancellation shape of a native cached-file read:
            // the blocking closure owns the allocated transport chunk.
            let chunk = tokio::task::spawn_blocking(move || {
                worker.wait(chunk.as_ref().map_or(0, |bytes| bytes.len()));
                chunk
            })
            .await
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
            if self.fail_read.load(Ordering::SeqCst) {
                return Err(BlobError::Unavailable(
                    "the native read failed after cancellation".into(),
                ));
            }
            return Ok(chunk);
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

struct ObservedStore {
    inner: hodei_hub::blob::InMemoryBlobStore,
    gate: Arc<MemoryGate>,
    pinned: bool,
    pause_open: AtomicBool,
    fail_open: AtomicBool,
    pause_before_allocation: AtomicBool,
    pause_read: Arc<AtomicBool>,
    fail_read: Arc<AtomicBool>,
    worker: Arc<BlockingRead>,
}

#[async_trait::async_trait]
impl BlobStore for ObservedStore {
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
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        self.inner.get_with(digest, policy).await
    }
    async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
        self.inner.length(digest).await
    }
    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        self.inner.read_range(digest, offset, length).await
    }
    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.inner.verify(digest).await
    }
    async fn put_sidecar(&self, name: &str, bytes: &[u8]) -> Result<(), BlobError> {
        self.inner.put_sidecar(name, bytes).await
    }
    async fn get_sidecar_bounded(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, BlobError> {
        assert!(
            self.gate.used.load(Ordering::SeqCst) >= 4 * max_bytes,
            "evidence reservation must precede its allocation"
        );
        // Model the file reader's geometric growth: capacity can be twice
        // the bounded wire length while the parsed table is also live.
        self.inner
            .get_sidecar_bounded(name, max_bytes)
            .await
            .map(|answer| {
                answer.map(|bytes| {
                    let mut grown = Vec::with_capacity(2 * max_bytes);
                    grown.extend_from_slice(&bytes);
                    grown
                })
            })
    }
    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        assert!(
            self.gate.used.load(Ordering::SeqCst)
                >= 4 * hodei_hub::integrity_manifest::MAX_MANIFEST_BYTES
                    + hodei_hub::blob::READ_CHUNK_CEILING_BYTES,
            "transport reservation must precede opening the native session"
        );
        if self.pause_open.load(Ordering::SeqCst) {
            let worker = self.worker.clone();
            let used = self.gate.used.clone();
            let before_allocation = self.pause_before_allocation.load(Ordering::SeqCst);
            tokio::task::spawn_blocking(move || {
                if before_allocation {
                    worker.wait(0);
                }
                let buffer = vec![0u8; 4096];
                if used.load(Ordering::SeqCst) < hodei_hub::blob::READ_CHUNK_CEILING_BYTES {
                    worker
                        .allocated_without_reservation
                        .store(true, Ordering::SeqCst);
                }
                if !before_allocation {
                    worker.wait(buffer.len());
                }
                buffer
            })
            .await
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
            if self.fail_open.load(Ordering::SeqCst) {
                return Err(BlobError::Unavailable(
                    "the native open failed after cancellation".into(),
                ));
            }
        }
        Ok(Box::new(ObservedSession {
            inner: self.inner.open_read(digest, request).await?,
            pause_read: self.pause_read.clone(),
            fail_read: self.fail_read.clone(),
            worker: self.worker.clone(),
        }))
    }
    async fn open_manifest_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Option<Box<dyn BlobReadSession>>, BlobError> {
        if self.pinned {
            self.open_read(digest, request).await.map(Some)
        } else {
            Ok(None)
        }
    }
}

async fn observed_source(
    pinned: bool,
    ceiling: usize,
) -> (
    Arc<ObservedStore>,
    Arc<InMemoryManifestAuthority>,
    ContentDigest,
    Vec<u8>,
) {
    let content = vec![7u8; TRACKED_BLOCK * 3 + 17];
    let inner = hodei_hub::blob::InMemoryBlobStore::empty();
    let digest = inner.put(&content).await.unwrap();
    let authority = Arc::new(InMemoryManifestAuthority::default());
    // Seal with the ordinary store before enabling the observation probes.
    seal_registered(
        &inner,
        &*authority,
        &digest,
        content.len() as u64,
        TRACKED_BLOCK as u64,
    )
    .await
    .unwrap();
    let store = Arc::new(ObservedStore {
        inner,
        pinned,
        pause_open: AtomicBool::new(false),
        fail_open: AtomicBool::new(false),
        pause_before_allocation: AtomicBool::new(false),
        pause_read: Arc::new(AtomicBool::new(false)),
        fail_read: Arc::new(AtomicBool::new(false)),
        worker: Arc::new(BlockingRead::default()),
        gate: Arc::new(MemoryGate {
            used: Arc::new(AtomicUsize::new(0)),
            peak: AtomicUsize::new(0),
            ceiling,
        }),
    });
    (store, authority, digest, content)
}

#[tokio::test]
async fn global_fragment_reservations_precede_allocations_and_outlive_all_frame_owners() {
    let _guard = SEQUENTIAL.lock().await;
    use hodei_hub::blob::READ_CHUNK_CEILING_BYTES;
    use hodei_hub::integrity_manifest::MAX_MANIFEST_BYTES;
    let evidence = 4 * MAX_MANIFEST_BYTES;
    let ceiling = evidence + READ_CHUNK_CEILING_BYTES + 2 * TRACKED_BLOCK;
    for pinned in [false, true] {
        let (store, authority, digest, content) = observed_source(pinned, ceiling).await;
        let source = VerifiedManifestSource::open_with_gate(
            store.clone(),
            &*authority,
            &digest,
            content.len() as u64,
            store.gate.clone(),
        )
        .await
        .unwrap();
        assert_eq!(store.gate.used.load(Ordering::SeqCst), evidence);
        LIVE_BLOCK_ALLOCATIONS.store(0, Ordering::SeqCst);
        LIVE_BLOCK_RESERVATIONS.store(0, Ordering::SeqCst);
        BLOCK_ORDER_BROKEN.store(false, Ordering::SeqCst);
        TRACK_BLOCK_ORDER.store(true, Ordering::SeqCst);
        let mut window = source
            .the_window(13, (TRACKED_BLOCK * 3 - 13) as u64)
            .await
            .unwrap();
        let first = window.the_next_chunk().await.unwrap().unwrap();
        let clone = first.clone();
        let second = window.the_next_chunk().await.unwrap().unwrap();
        assert_eq!(LIVE_BLOCK_ALLOCATIONS.load(Ordering::SeqCst), 2);
        assert_eq!(store.gate.used.load(Ordering::SeqCst), ceiling);
        assert!(
            window.the_next_chunk().await.is_err(),
            "retained frames exhaust the real block capacity"
        );
        assert!(window.the_next_chunk().await.unwrap().is_none());
        drop(window);
        drop(source);
        assert_eq!(store.gate.used.load(Ordering::SeqCst), 2 * TRACKED_BLOCK);
        drop(first);
        assert_eq!(LIVE_BLOCK_ALLOCATIONS.load(Ordering::SeqCst), 2);
        drop(clone);
        assert_eq!(store.gate.used.load(Ordering::SeqCst), TRACKED_BLOCK);
        drop(second);
        assert_eq!(store.gate.used.load(Ordering::SeqCst), 0);
        assert_eq!(LIVE_BLOCK_ALLOCATIONS.load(Ordering::SeqCst), 0);
        assert!(
            !BLOCK_ORDER_BROKEN.load(Ordering::SeqCst),
            "allocation must follow reservation; free must precede release"
        );
        assert_eq!(store.gate.peak.load(Ordering::SeqCst), ceiling);
        TRACK_BLOCK_ORDER.store(false, Ordering::SeqCst);
    }
}

async fn wait_for_counter(counter: &AtomicUsize, expected: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while counter.load(Ordering::SeqCst) != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn global_fragment_cancelling_native_open_keeps_transport_until_worker_finishes() {
    let _guard = SEQUENTIAL.lock().await;
    let evidence = 4 * hodei_hub::integrity_manifest::MAX_MANIFEST_BYTES;
    let transport = hodei_hub::blob::READ_CHUNK_CEILING_BYTES;
    for pinned in [false, true] {
        for (fail, before_allocation) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let (store, authority, digest, content) =
                observed_source(pinned, evidence + transport + TRACKED_BLOCK).await;
            let _release = ReleaseWorker(store.worker.clone());
            let source = VerifiedManifestSource::open_with_gate(
                store.clone(),
                &*authority,
                &digest,
                content.len() as u64,
                store.gate.clone(),
            )
            .await
            .unwrap();
            store.pause_open.store(true, Ordering::SeqCst);
            store.fail_open.store(fail, Ordering::SeqCst);
            store
                .pause_before_allocation
                .store(before_allocation, Ordering::SeqCst);
            if pinned {
                let mut opening = Box::pin(source.the_window(0, TRACKED_BLOCK as u64));
                assert!(
                    tokio::time::timeout(std::time::Duration::from_millis(5), &mut opening)
                        .await
                        .is_err()
                );
                wait_for_counter(&store.worker.entered, 1).await;
                drop(opening);
            } else {
                let mut opening = Box::pin(source.the_whole());
                assert!(
                    tokio::time::timeout(std::time::Duration::from_millis(5), &mut opening)
                        .await
                        .is_err()
                );
                wait_for_counter(&store.worker.entered, 1).await;
                drop(opening);
            }
            assert_eq!(
                store.gate.used.load(Ordering::SeqCst),
                evidence + transport,
                "cancellation cannot return permits while native open is queued or running"
            );
            drop(source);
            assert_eq!(
                store.gate.used.load(Ordering::SeqCst),
                transport,
                "cancellation cannot return permits while the native open owns memory"
            );
            assert_eq!(
                store.worker.retained.load(Ordering::SeqCst),
                if before_allocation { 0 } else { 4096 }
            );
            store.worker.release();
            wait_for_counter(&store.gate.used, 0).await;
            assert_eq!(store.worker.retained.load(Ordering::SeqCst), 0);
            assert!(
                !store
                    .worker
                    .allocated_without_reservation
                    .load(Ordering::SeqCst),
                "a queued native worker must retain admission before it allocates"
            );
        }
    }
}

#[tokio::test]
async fn global_fragment_cancelling_native_chunk_keeps_transport_until_worker_finishes() {
    let _guard = SEQUENTIAL.lock().await;
    let evidence = 4 * hodei_hub::integrity_manifest::MAX_MANIFEST_BYTES;
    let transport = hodei_hub::blob::READ_CHUNK_CEILING_BYTES;
    for pinned in [false, true] {
        for fail in [false, true] {
            let (store, authority, digest, content) =
                observed_source(pinned, evidence + transport + TRACKED_BLOCK).await;
            let _release = ReleaseWorker(store.worker.clone());
            let source = VerifiedManifestSource::open_with_gate(
                store.clone(),
                &*authority,
                &digest,
                content.len() as u64,
                store.gate.clone(),
            )
            .await
            .unwrap();
            let mut window = source
                .the_window(13, (TRACKED_BLOCK * 2) as u64)
                .await
                .unwrap();
            store.pause_read.store(true, Ordering::SeqCst);
            store.fail_read.store(fail, Ordering::SeqCst);
            let mut reading = Box::pin(window.the_next_chunk());
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(5), &mut reading)
                    .await
                    .is_err()
            );
            wait_for_counter(&store.worker.retained, hodei_hub::blob::READ_CHUNK_BYTES).await;
            drop(reading);
            drop(window);
            drop(source);
            assert_eq!(
                store.worker.retained.load(Ordering::SeqCst),
                hodei_hub::blob::READ_CHUNK_BYTES
            );
            assert_eq!(
                store.gate.used.load(Ordering::SeqCst),
                transport,
                "cancellation cannot return permits while the native chunk is still allocated"
            );
            store.worker.release();
            wait_for_counter(&store.gate.used, 0).await;
            assert_eq!(store.worker.retained.load(Ordering::SeqCst), 0);
        }
    }
}

#[tokio::test]
async fn global_fragment_maximum_evidence_capacity_fits_its_preallocation_reservation() {
    let _guard = SEQUENTIAL.lock().await;
    use hodei_hub::integrity_manifest::{MAX_MANIFEST_BLOCKS, MAX_MANIFEST_BYTES, MIN_BLOCK_BYTES};
    let evidence_budget = 4 * MAX_MANIFEST_BYTES;
    let (store, authority, digest, _) = observed_source(false, evidence_budget).await;
    let manifest = IntegrityManifest {
        version: MANIFEST_VERSION,
        algorithm: 1,
        block_size: MIN_BLOCK_BYTES,
        total_length: u64::from(MAX_MANIFEST_BLOCKS) * MIN_BLOCK_BYTES,
        blob_digest: digest.clone(),
        block_hashes: vec![[7u8; 32]; MAX_MANIFEST_BLOCKS as usize],
    };
    let wire = manifest.the_bytes();
    assert!(wire.len() <= MAX_MANIFEST_BYTES);
    store
        .inner
        .put_sidecar(&the_manifest_sidecar_name(&digest), &wire)
        .await
        .unwrap();
    authority
        .register_the_manifest(
            &digest,
            ManifestRecord {
                version: MANIFEST_VERSION,
                manifest_digest: ContentDigest::of_bytes(&wire),
            },
        )
        .await
        .unwrap();
    begin();
    let source = VerifiedManifestSource::open_with_gate(
        store.clone(),
        &*authority,
        &digest,
        manifest.total_length,
        store.gate.clone(),
    )
    .await
    .unwrap();
    let peak = the_peak_extra() as usize;
    assert!(
        peak >= 2 * MAX_MANIFEST_BYTES + 32 * MAX_MANIFEST_BLOCKS as usize,
        "the witness must include actual wire capacity plus the parsed table: {peak}"
    );
    assert!(
        peak <= evidence_budget,
        "the evidence reservation must cover simultaneous capacities: {peak} > {evidence_budget}"
    );
    assert_eq!(store.gate.used.load(Ordering::SeqCst), evidence_budget);
    drop(source);
    assert_eq!(store.gate.used.load(Ordering::SeqCst), 0);
    println!(
        "test://hodei-artifacts/hsp462 evidence_peak={peak} evidence_reservation={evidence_budget}"
    );
}

struct WaitingAuthority;

#[async_trait::async_trait]
impl ManifestAuthority for WaitingAuthority {
    async fn the_manifest_record(
        &self,
        _: &ContentDigest,
    ) -> Result<Option<ManifestRecord>, IntegrityManifestError> {
        std::future::pending().await
    }
    async fn register_the_manifest(
        &self,
        _: &ContentDigest,
        _: ManifestRecord,
    ) -> Result<(), IntegrityManifestError> {
        unreachable!("this authority is read-only")
    }
}

#[tokio::test]
async fn global_fragment_cancelling_evidence_open_releases_its_reservation() {
    let _guard = SEQUENTIAL.lock().await;
    let evidence = 4 * hodei_hub::integrity_manifest::MAX_MANIFEST_BYTES;
    let (store, _, digest, content) = observed_source(false, evidence).await;
    let mut opening = Box::pin(VerifiedManifestSource::open_with_gate(
        store.clone(),
        &WaitingAuthority,
        &digest,
        content.len() as u64,
        store.gate.clone(),
    ));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(5), &mut opening)
            .await
            .is_err()
    );
    assert_eq!(store.gate.used.load(Ordering::SeqCst), evidence);
    drop(opening);
    assert_eq!(store.gate.used.load(Ordering::SeqCst), 0);
}
