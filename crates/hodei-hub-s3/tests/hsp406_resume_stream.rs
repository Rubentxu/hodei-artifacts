//! HSP-406 — the cold multipart resume verifies the staged object **by
//! stream**, with constant memory.
//!
//! The counter is the same deterministic witness as the file-store
//! suite: this binary installs a counting `#[global_allocator]` and
//! measures the peak extra memory the process holds **during the commit
//! of a cold-reopened multipart session**. The staged object is
//! ~10.5 MiB (three parts over the 5 MiB minimum part size); a
//! verification that collects the completed staging into one buffer
//! crosses the bound by its own size, and one that consumes the GET's
//! body chunk by chunk stays under it.
//!
//! ROJO (NO ENTREGA at the commit that introduces this file): today the
//! cold commit does `body.collect()` on the whole staged object and
//! `to_vec()` on top — the peak crosses the bound and the test names
//! it. The green streams the same GET.
//!
//! The benches are this lane's own: `HSP116_S3_CONTAINER` and
//! `HSP139_S3_CONTAINER` name THIS suite's containers, so the run never
//! tramples another lane's server.

mod common;

// Only THIS binary carries the counting allocator: the other suites and
// the bench keep the system allocator untouched.
#[path = "common/memory_counter.rs"]
mod memory_counter;

use memory_counter::{begin, the_peak_extra};

use aws_sdk_s3::Client;
use hodei_hub::blob::{BlobStore, CommitExpectation};
use hodei_hub_s3::{S3BackendProfile, S3BlobConfig, S3BlobStore};
use sha2::{Digest, Sha256};

/// The staged object: 10.5 MiB — parts of 5 MiB, 5 MiB and 0.5 MiB over
/// the minimum part size. The last part is the only one flying inside
/// the measured window, and it is small; a whole-staging collect is what
/// the counter must catch.
const STAGING_BYTES: usize = 10 * 1024 * 1024 + 512 * 1024;
const PART_SIZE: usize = 5 * 1024 * 1024;

/// The bound a streaming verifier respects: the transport's own chunks
/// plus the store's working set. A collect of the staging is far above
/// it.
const STREAM_BOUND: usize = 4 * 1024 * 1024;

fn the_content() -> Vec<u8> {
    let mut bytes = Vec::with_capacity(STAGING_BYTES);
    let mut seed = 0xbeef_u32;
    for _ in 0..STAGING_BYTES {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        bytes.push((seed >> 24) as u8);
    }
    bytes
}

fn the_digest_of(content: &[u8]) -> hodei_evidence::ContentDigest {
    let mut hasher = Sha256::new();
    hasher.update(content);
    hodei_evidence::ContentDigest::sha256(hex_of(&hasher.finalize()))
}

fn hex_of(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// The shared battery: a session A fills a multipart, leaves what is
/// durable in the store, hands the handle to the journal, and a cold
/// session B resumes it, resends the tail the buffer owed and commits.
/// The commit's peak extra memory is the counter; the bound is the
/// barrier.
async fn the_cold_resume_verifies_by_stream(store: &S3BlobStore, client: &Client) {
    let content = the_content();
    let digest = the_digest_of(&content);

    let mut session = store.begin().await.expect("the staging opens");
    for chunk in content.chunks(1024 * 1024) {
        session.append(chunk).await.expect("the part is written");
    }
    // What the journal can declare: the bytes the SERVER confirmed. The
    // buffer's tail is not durable; the client resends it on resume.
    let declared = session.flush_durable().await.expect("the durable offset");
    let handle = session
        .the_staging_handle()
        .expect("the multipart hands a handle")
        .to_owned();
    session.mark_durable();
    drop(session);
    assert!(declared > 0 && declared < content.len() as u64);

    // The cold reopen: another session, another process, same journal
    // offset. The store is the authority on the parts (ListParts and the
    // prefix that sums the declared offset).
    let mut cold = store.resume(&handle, declared).await.expect("the resume");
    assert!(
        !cold.the_digest_covers_all(),
        "a cold resume cannot claim a full local digest"
    );
    assert_eq!(cold.bytes_written(), declared, "the offset is the journal's");
    // The tail the buffer owed comes back through the resumed session:
    // its hasher stays partial, and the commit verifies against the
    // store.
    cold.append(&content[declared as usize..])
        .await
        .expect("the tail is written");

    // THE COUNTER: complete, verify, copy and clean, all inside the
    // window.
    begin();
    let committed = cold
        .commit(CommitExpectation {
            digest: digest.clone(),
            length: content.len() as u64,
        })
        .await;
    let peak = the_peak_extra();

    committed.expect("the cold resume commits");
    assert!(
        peak <= STREAM_BOUND,
        "NO ENTREGA (HSP-406 ROJO): the cold commit held {peak} extra bytes \
         in the process (bound {STREAM_BOUND}) -- the staged object was \
         collected whole instead of verified by stream"
    );

    // The verification was honest and the publication complete.
    assert_eq!(
        store
            .length(&digest)
            .await
            .expect("the blob is published"),
        content.len() as u64,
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
    // And no staging is left behind: the normal-object leftovers of the
    // publication are not of this store.
    let leftovers = client
        .list_objects_v2()
        .bucket(store_the_bucket(store))
        .prefix("staging/")
        .send()
        .await
        .expect("the staging prefix lists");
    assert!(
        leftovers.contents().is_empty(),
        "the commit left staging leftovers"
    );
}

/// The bucket of a store, for the leftover listing. The store does not
/// publish it; the tests build the store themselves and keep the name.
static BUCKETS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn remember_the_bucket(name: &str) {
    BUCKETS
        .lock()
        .expect("the bucket registry is not poisoned")
        .push(name.to_owned());
}

fn store_the_bucket(_store: &S3BlobStore) -> String {
    BUCKETS
        .lock()
        .expect("the bucket registry is not poisoned")
        .last()
        .cloned()
        .expect("the bucket of the store under test")
}

/// The LocalStack bench of THIS lane.
#[tokio::test]
async fn localstack_cold_resume_verifies_by_stream() {
    let bucket = common::localstack::a_unique_bucket("hsp406-stream");
    let client = common::localstack::a_client().await;
    common::localstack::a_bucket(&client, &bucket).await;
    remember_the_bucket(&bucket);
    let store = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(&bucket)
            .with_profile(S3BackendProfile::Localstack)
            .with_part_size(PART_SIZE),
    )
    .expect("the store opens");
    the_cold_resume_verifies_by_stream(&store, &client).await;
}

/// The RustFS bench of THIS lane: the real server's word next to the
/// emulator's.
#[tokio::test]
async fn rustfs_cold_resume_verifies_by_stream() {
    let bucket = common::rustfs::a_unique_bucket("hsp406-stream");
    let client = common::rustfs::a_client().await;
    common::rustfs::a_bucket(&client, &bucket).await;
    remember_the_bucket(&bucket);
    let store = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(&bucket)
            .with_profile(S3BackendProfile::Rustfs)
            .with_part_size(PART_SIZE),
    )
    .expect("the store opens");
    the_cold_resume_verifies_by_stream(&store, &client).await;
}
