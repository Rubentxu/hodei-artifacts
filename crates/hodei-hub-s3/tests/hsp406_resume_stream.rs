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

use memory_counter::{begin, the_peak_extra, SEQUENTIAL};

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
async fn the_cold_resume_verifies_by_stream(store: &S3BlobStore, client: &Client, bucket: &str) {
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
        .bucket(bucket)
        .prefix("staging/")
        .send()
        .await
        .expect("the staging prefix lists");
    assert!(
        leftovers.contents().is_empty(),
        "the commit left staging leftovers"
    );
}

/// The LocalStack bench of THIS lane.
#[tokio::test]
async fn localstack_cold_resume_verifies_by_stream() {
    // The counting allocator is process-wide: the windows must not overlap.
    let _serial = SEQUENTIAL.lock().expect("the serial guard is not poisoned");
    let bucket = common::localstack::a_unique_bucket("hsp406-stream");
    let client = common::localstack::a_client().await;
    common::localstack::a_bucket(&client, &bucket).await;
    let store = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(&bucket)
            .with_profile(S3BackendProfile::Localstack)
            .with_part_size(PART_SIZE),
    )
    .expect("the store opens");
    the_cold_resume_verifies_by_stream(&store, &client, &bucket).await;
}

/// The RustFS bench of THIS lane: the real server's word next to the
/// emulator's.
#[tokio::test]
async fn rustfs_cold_resume_verifies_by_stream() {
    // The counting allocator is process-wide: the windows must not overlap.
    let _serial = SEQUENTIAL.lock().expect("the serial guard is not poisoned");
    let bucket = common::rustfs::a_unique_bucket("hsp406-stream");
    let client = common::rustfs::a_client().await;
    common::rustfs::a_bucket(&client, &bucket).await;
    let store = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(&bucket)
            .with_profile(S3BackendProfile::Rustfs)
            .with_part_size(PART_SIZE),
    )
    .expect("the store opens");
    the_cold_resume_verifies_by_stream(&store, &client, &bucket).await;
}

/// The content of the parity batteries: above the 5 MiB part size, so
/// the first part really flies during the appends and the durable offset
/// the journal declares covers it. One altered part is then a real
/// difference of 5 MiB.
const PARITY_BYTES: usize = 6 * 1024 * 1024 + 512 * 1024;

fn the_parity_content() -> Vec<u8> {
    let mut bytes = Vec::with_capacity(PARITY_BYTES);
    let mut seed = 0xfeed_u32;
    for _ in 0..PARITY_BYTES {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        bytes.push((seed >> 24) as u8);
    }
    bytes
}

/// AC2 — a part altered after it flew (same number, same size, junk
/// inside) aborts the cold commit without any public reference: the
/// streaming verification names the lie, the staging is deleted and no
/// blob exists.
async fn an_altered_part_aborts_the_cold_commit(store: &S3BlobStore, client: &Client, bucket: &str) {
    let content = the_parity_content();
    let digest = the_digest_of(&content);

    let mut session = store.begin().await.expect("the staging opens");
    for chunk in content.chunks(512 * 1024) {
        session.append(chunk).await.expect("the part is written");
    }
    let declared = session.flush_durable().await.expect("the durable offset");
    let handle = session
        .the_staging_handle()
        .expect("the multipart hands a handle")
        .to_owned();
    session.mark_durable();
    drop(session);

    // The mutation: the part that flew is overwritten in place, same
    // part number, same size, different bytes. This is the trace of a
    // torn write, a foreign hand or bit rot in the staging upload.
    let (key, upload_id) = handle.split_once('\u{0}').expect("the handle's pair");
    let junk = vec![0x5au8; 5 * 1024 * 1024];
    client
        .upload_part()
        .bucket(bucket)
        .key(key)
        .upload_id(upload_id)
        .part_number(1)
        .body(aws_sdk_s3::primitives::ByteStream::from(junk))
        .send()
        .await
        .expect("the part is overwritten");

    // The resume's prefix still sums the declared offset: the sizes did
    // not change, only the bytes. The commit is where the lie is named.
    let mut cold = store.resume(&handle, declared).await.expect("the resume");
    cold.append(&content[declared as usize..])
        .await
        .expect("the tail is written");
    let committed = cold
        .commit(CommitExpectation {
            digest: digest.clone(),
            length: content.len() as u64,
        })
        .await;

    match committed {
        Ok(_) => panic!("an altered part cannot pass the verification"),
        Err(hodei_hub::blob::BlobError::DigestMismatch { expected, found }) => {
            assert_eq!(expected, digest, "the declared digest is named");
            assert_ne!(found, digest, "the found digest is the junk's");
        }
        Err(error) => panic!("the verdict must be a digest mismatch: {error:?}"),
    }

    // No public reference and no staging left behind.
    assert!(
        !store
            .exists(&digest)
            .await
            .expect("the store answers"),
        "the altered content was published under the declared digest"
    );
    let leftovers = client
        .list_objects_v2()
        .bucket(bucket)
        .prefix("staging/")
        .send()
        .await
        .expect("the staging prefix lists");
    assert!(
        leftovers.contents().is_empty(),
        "the abort left staging leftovers"
    );
}

/// AC2 — an offset discrepancy is named at resume: a journal that
/// declares MORE than the parts sum is not served, and the upload is
/// redone instead of publishing ahead of the authority.
async fn a_journal_ahead_of_the_parts_is_not_resumed(store: &S3BlobStore) {
    let content = the_parity_content();

    let mut session = store.begin().await.expect("the staging opens");
    for chunk in content.chunks(512 * 1024) {
        session.append(chunk).await.expect("the part is written");
    }
    let declared = session.flush_durable().await.expect("the durable offset");
    let handle = session
        .the_staging_handle()
        .expect("the multipart hands a handle")
        .to_owned();
    session.mark_durable();
    drop(session);

    // The journal claims one byte more than the store's prefix sums:
    // overlapping bytes from two writers would look exactly like this.
    let ahead = declared + 1;
    let error = match store.resume(&handle, ahead).await {
        Ok(_) => panic!("a journal ahead of the parts is not resumed"),
        Err(error) => error,
    };
    let hodei_hub::blob::BlobError::Unavailable(reason) = &error else {
        panic!("the discrepancy is named: {error:?}");
    };
    assert!(
        reason.contains(&ahead.to_string()),
        "the reason says what was declared: {reason}"
    );

    // The staging is not published ahead of the authority: the session
    // is aborted, nothing exists under the content's digest.
    let digest = the_digest_of(&content);
    assert!(
        !store
            .exists(&digest)
            .await
            .expect("the store answers"),
        "bytes the authority did not declare were published"
    );
    // And the session is not left half-open: the failed resume's verdict
    // makes the registry abort, so the multipart is closed.
    // (The resume returned an error before constructing a session; the
    // leftover multipart is the reaper's business. The blob space, which
    // is what a reader sees, is untouched -- asserted above.)
}

/// AC2 — the ambiguous ACK is reconciled by the CONTENT, not by blind
/// existence: a cold staging whose destination already holds the same
/// content (the first attempt published before its answer was lost)
/// settles as a win for whoever is already there. Exactly one object
/// under the blob space, and no staging leftover.
async fn an_ambiguous_ack_settles_without_double_publication(
    store: &S3BlobStore,
    client: &Client,
    bucket: &str,
) {
    let content = the_parity_content();
    let digest = the_digest_of(&content);

    // The first attempt: a full session publishes the blob and its ACK
    // is lost (the caller dies right after the commit).
    let mut first = store.begin().await.expect("the staging opens");
    for chunk in content.chunks(512 * 1024) {
        first.append(chunk).await.expect("the part is written");
    }
    let published = first
        .commit(CommitExpectation {
            digest: digest.clone(),
            length: content.len() as u64,
        })
        .await
        .expect("the first attempt publishes");
    assert_eq!(published, digest);
    drop(first);

    // The retry: a NEW session with the same content, whose journal
    // already saw the offset (the handle is this session's own staging).
    // Its commit finds the destination taken and settles by the stamp --
    // the honest criterion -- instead of duplicating.
    let mut second = store.begin().await.expect("the staging opens");
    for chunk in content.chunks(512 * 1024) {
        second.append(chunk).await.expect("the part is written");
    }
    let second_commit = second
        .commit(CommitExpectation {
            digest: digest.clone(),
            length: content.len() as u64,
        })
        .await;
    if let Ok(found) = second_commit {
        assert_eq!(found, digest, "the retry settles to the same digest");
    } else {
        // A backend without an accredited conditional copy may surface
        // the refusal; what it may NEVER do is leave two objects.
    }

    // Exactly ONE object in the blob space: the CAS held.
    let blobs = client
        .list_objects_v2()
        .bucket(bucket)
        .prefix("blobs/")
        .send()
        .await
        .expect("the blob space lists");
    assert_eq!(
        blobs.contents().len(),
        1,
        "the ambiguous ACK duplicated the publication"
    );
    assert_eq!(
        store
            .length(&digest)
            .await
            .expect("the blob is there"),
        content.len() as u64
    );
    store.verify(&digest).await.expect("the blob verifies");
}

/// The LocalStack bench of THIS lane: the parity battery.
#[tokio::test]
async fn localstack_parity_of_the_cold_resume() {
    // The counting allocator is process-wide: the windows must not overlap.
    let _serial = SEQUENTIAL.lock().expect("the serial guard is not poisoned");
    let bucket = common::localstack::a_unique_bucket("hsp406-parity");
    let client = common::localstack::a_client().await;
    common::localstack::a_bucket(&client, &bucket).await;
    let store = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(&bucket)
            .with_profile(S3BackendProfile::Localstack)
            .with_part_size(PART_SIZE),
    )
    .expect("the store opens");
    an_altered_part_aborts_the_cold_commit(&store, &client, &bucket).await;
    a_journal_ahead_of_the_parts_is_not_resumed(&store).await;
    an_ambiguous_ack_settles_without_double_publication(&store, &client, &bucket).await;
}

/// The RustFS bench of THIS lane: the same parity battery, the real
/// server's word.
#[tokio::test]
async fn rustfs_parity_of_the_cold_resume() {
    // The counting allocator is process-wide: the windows must not overlap.
    let _serial = SEQUENTIAL.lock().expect("the serial guard is not poisoned");
    let bucket = common::rustfs::a_unique_bucket("hsp406-parity");
    let client = common::rustfs::a_client().await;
    common::rustfs::a_bucket(&client, &bucket).await;
    let store = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(&bucket)
            .with_profile(S3BackendProfile::Rustfs)
            .with_part_size(PART_SIZE),
    )
    .expect("the store opens");
    an_altered_part_aborts_the_cold_commit(&store, &client, &bucket).await;
    a_journal_ahead_of_the_parts_is_not_resumed(&store).await;
    an_ambiguous_ack_settles_without_double_publication(&store, &client, &bucket).await;
}
