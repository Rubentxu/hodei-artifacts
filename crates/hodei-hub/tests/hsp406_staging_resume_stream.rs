//! HSP-406 — the cold resume verifies the staging **by stream**, with
//! constant memory.
//!
//! The counter is deterministic and needs no allocator hooks in the
//! product: this test binary installs a counting `#[global_allocator]`
//! and measures the peak extra memory the process holds **during the
//! commit of a cold-reopened session**. The staging is 16 MiB; a
//! verification that collects it whole shows up as a peak tens of MiB
//! above the baseline, and one that streams it in bounded chunks stays
//! under the bound. The barrier is the bound; nothing else.
//!
//! ROJO (NO ENTREGA at the commit that introduces this file): today the
//! cold commit does `tokio::fs::read` of the whole staging into one
//! `Vec<u8>` — the peak crosses the bound and the test names it.
//! The green is the streaming verifier: same digest, same verdicts,
//! bounded buffer.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use hodei_hub::blob::{BlobError, BlobStore, CommitExpectation, FileBlobStore};
use sha2::{Digest, Sha256};

/// The counting allocator: what the process holds at any instant, and
/// the peak it reached since the last `memory::begin`. Only this test
/// binary carries it; no other suite is affected.
#[global_allocator]
static GLOBAL: Counting = Counting;

struct Counting;

/// The whole-process witness is ONE counter: the tests of this binary
/// hold this guard for their whole body, so the windows never overlap,
/// whatever the runner's thread count.
static SEQUENTIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static BASELINE: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe {
            let pointer = System.alloc(layout);
            if !pointer.is_null() {
                let current = CURRENT.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
                PEAK.fetch_max(current, Ordering::Relaxed);
            }
            pointer
        }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe {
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

/// The memory witness the tests read.
mod memory {
    use std::sync::atomic::Ordering;

    /// Starts a window: the peak is rebased on what the process holds
    /// right now.
    pub fn begin() {
        let current = super::CURRENT.load(Ordering::Relaxed);
        super::PEAK.store(current, Ordering::Relaxed);
        super::BASELINE.store(current, Ordering::Relaxed);
    }

    /// Ends the window: the highest extra memory the process held at any
    /// instant since `begin`, in bytes.
    pub fn the_peak_extra() -> usize {
        super::PEAK.load(Ordering::Relaxed) - super::BASELINE.load(Ordering::Relaxed)
    }
}

/// The content of the staging: 16 MiB of distinguishable bytes. Big
/// enough that a whole-staging collect dwarfs every transient buffer of
/// the store, small enough that the test stays fast.
const STAGING_BYTES: usize = 16 * 1024 * 1024;

/// The bound a streaming verifier respects: one bounded chunk plus the
/// store's own working set. A collect of the staging is more than four
/// times above it.
const STREAM_BOUND: usize = 4 * 1024 * 1024;

fn the_content() -> Vec<u8> {
    the_pattern(STAGING_BYTES)
}

fn the_pattern(size: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(size);
    let mut seed = 0x5eed_u32;
    for _ in 0..size {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        bytes.push((seed >> 24) as u8);
    }
    bytes
}

fn the_digest_of(content: &[u8]) -> hodei_evidence::ContentDigest {
    hodei_evidence::ContentDigest::sha256(hex_of(&Sha256::digest(content)))
}

fn hex_of(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// AC1 — the cold resume (created by A, reopened by B) commits with
/// constant memory: one continuous bounded-chunk read of the staging,
/// no collect of it. The peak the counting allocator saw during the
/// commit is the counter.
#[tokio::test]
async fn a_cold_resume_commits_with_constant_memory_no_collect_of_the_staging() {
    // The counting allocator is process-wide: the windows must not overlap.
    let _serial = SEQUENTIAL.lock().await;
    let root = tempfile::tempdir().expect("a scratch root");
    let store = FileBlobStore::new(root.path()).expect("the file store");
    let content = the_content();
    let digest = the_digest_of(&content);

    // Session A writes the whole content and hands the staging to the
    // journal: durable, so the Drop keeps the file, and the handle is
    // what B reopens.
    let mut session = store.begin().await.expect("the session opens");
    for chunk in content.chunks(1024 * 1024) {
        session.append(chunk).await.expect("the chunk is written");
    }
    let handle = session
        .the_staging_handle()
        .expect("the file store hands a handle")
        .to_owned();
    let written = session.bytes_written();
    session.mark_durable();
    drop(session);

    // Session B reopens cold, against the offset the journal declared.
    let mut cold = store.resume(&handle, written).await.expect("the resume");
    assert!(
        !cold.the_digest_covers_all(),
        "a cold resume cannot claim a full local digest"
    );

    // THE COUNTER: the whole commit inside the window. The verification
    // of the staging happens here; what the process held above the
    // baseline at any instant is the peak.
    memory::begin();
    let committed = cold
        .commit(CommitExpectation {
            digest: digest.clone(),
            length: written,
        })
        .await;
    let peak = memory::the_peak_extra();

    committed.expect("the cold resume commits");
    assert!(
        peak <= STREAM_BOUND,
        "NO ENTREGA (HSP-406 ROJO): the cold commit held {peak} extra bytes \
         in the process (bound {STREAM_BOUND}) -- the staging was collected \
         whole instead of verified by stream"
    );

    // The verification was honest: every byte passed through the stream,
    // and the published blob is exactly the declared content.
    assert_eq!(
        store.length(&digest).await.expect("the blob is published"),
        written,
        "the published blob is not the declared length"
    );
    store.verify(&digest).await.expect("the blob verifies");
    let read_back = store.get(&digest).await.expect("the blob reads back");
    assert_eq!(read_back.len(), content.len());
    assert!(
        read_back
            .chunks(4096)
            .zip(content.chunks(4096))
            .all(|(a, b)| a == b),
        "the published bytes are not the declared content"
    );
}

/// AC1 (parity) — the hot path keeps its cheap honest check: a session
/// whose hasher covers all the bytes does NOT re-read the staging, and
/// its commit stays inside the same bound with the content never
/// leaving the hasher.
#[tokio::test]
async fn a_hot_commit_does_not_reread_the_staging() {
    // The counting allocator is process-wide: the windows must not overlap.
    let _serial = SEQUENTIAL.lock().await;
    let root = tempfile::tempdir().expect("a scratch root");
    let store = FileBlobStore::new(root.path()).expect("the file store");
    let content = the_content();
    let digest = the_digest_of(&content);

    let mut session = store.begin().await.expect("the session opens");
    for chunk in content.chunks(1024 * 1024) {
        session.append(chunk).await.expect("the chunk is written");
    }
    assert!(session.the_digest_covers_all());

    memory::begin();
    let committed = session
        .commit(CommitExpectation {
            digest: digest.clone(),
            length: content.len() as u64,
        })
        .await;
    let peak = memory::the_peak_extra();

    assert!(
        peak <= STREAM_BOUND,
        "the hot commit re-read the staging: {peak} extra bytes held \
         (bound {STREAM_BOUND})"
    );
    assert_eq!(
        committed.expect("the hot commit"),
        digest,
        "the hot commit published the declared digest"
    );
}

/// AC2 — a staging whose bytes were ALTERED after the parts went in
/// (same size, one byte of the middle changed) aborts the cold commit
/// without any public reference: the streaming verification catches it,
/// the staging is removed and no blob exists.
#[tokio::test]
async fn an_altered_staging_aborts_the_cold_commit_without_a_public_reference() {
    let root = tempfile::tempdir().expect("a scratch root");
    let store = FileBlobStore::new(root.path()).expect("the file store");
    let content = the_pattern(512 * 1024);
    let digest = the_digest_of(&content);

    let mut session = store.begin().await.expect("the session opens");
    for chunk in content.chunks(64 * 1024) {
        session.append(chunk).await.expect("the chunk is written");
    }
    let handle = session
        .the_staging_handle()
        .expect("the file store hands a handle")
        .to_owned();
    let written = session.bytes_written();
    session.mark_durable();
    drop(session);

    // The mutation: same size, one byte of the middle flipped. This is
    // what a torn page, a foreign hand in the staging directory or a
    // bit rot looks like: no offset change, no length change, only
    // different bytes.
    let staging_path = std::path::Path::new(&handle);
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(staging_path)
            .expect("the staging opens for the mutation");
        file.seek(SeekFrom::Start(written / 2))
            .expect("the seek lands");
        file.write_all(&[0x5a]).expect("the byte is flipped");
    }

    // The cold resume takes the journal's offset as truth and commits:
    // the streaming verification is what names the lie.
    let mut cold = store.resume(&handle, written).await.expect("the resume");
    let committed = cold
        .commit(CommitExpectation {
            digest: digest.clone(),
            length: written,
        })
        .await;

    let (expected, found) = match committed {
        Ok(_) => panic!("an altered staging cannot pass the verification"),
        Err(BlobError::DigestMismatch { expected, found }) => (expected, found),
        Err(error) => panic!("the verdict must be a digest mismatch: {error:?}"),
    };
    assert_eq!(expected, digest, "the declared digest is named");
    assert_ne!(found, digest, "the found digest is the altered content's");

    // No public reference: the blob was never published and the staging
    // is gone.
    assert!(
        !store.exists(&digest).await.expect("the store answers"),
        "the altered content was published under the declared digest"
    );
    assert!(
        !staging_path.exists(),
        "the altered staging was not removed"
    );
}

/// AC2 — an offset discrepancy is named at resume: a staging that holds
/// FEWER bytes than the journal declared is not reopened, and nothing
/// is published over doubtful bytes.
#[tokio::test]
async fn a_staging_short_of_the_declared_offset_is_not_resumed() {
    let root = tempfile::tempdir().expect("a scratch root");
    let store = FileBlobStore::new(root.path()).expect("the file store");
    let content = the_pattern(512 * 1024);
    let digest = the_digest_of(&content);

    let mut session = store.begin().await.expect("the session opens");
    for chunk in content.chunks(64 * 1024) {
        session.append(chunk).await.expect("the chunk is written");
    }
    let handle = session
        .the_staging_handle()
        .expect("the file store hands a handle")
        .to_owned();
    let written = session.bytes_written();
    session.mark_durable();
    drop(session);

    // The disk lost the tail: the staging is shorter than the journal's
    // truth. The authority cannot owe bytes to the disk.
    let staging_path = std::path::Path::new(&handle);
    let truncated = written - 4096;
    std::fs::File::options()
        .write(true)
        .open(staging_path)
        .expect("the staging opens")
        .set_len(truncated)
        .expect("the staging is truncated");

    let reason = match store.resume(&handle, written).await {
        Err(BlobError::Unavailable(reason)) => reason,
        Err(error) => panic!("the offset discrepancy is named: {error:?}"),
        Ok(_) => panic!("a short staging is not reopened"),
    };
    assert!(
        reason.contains(&format!("{truncated}")) && reason.contains(&format!("{written}")),
        "the reason says what is there and what was declared: {reason}"
    );

    // Nothing was published over doubtful bytes.
    assert!(
        !store.exists(&digest).await.expect("the store answers"),
        "a staging the authority cannot vouch for was published"
    );
    assert!(
        staging_path.exists(),
        "the doubtful staging was deleted behind the journal's back"
    );
}
