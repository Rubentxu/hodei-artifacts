//! HSP-417 — [LST-14] the consumption of the integrity manifest on the
//! object store.
//!
//! The manifest of the hub (`hodei_hub::integrity_manifest`) is sealed
//! and consumed through the `BlobStore` seam, so the object store owes
//! exactly three small things (AC#3, opt-in, no second database):
//!
//! - the sidecars live in the SAME bucket, under the convention
//!   `manifests/<hex>`; the census only lists `blobs/`, so the evidence
//!   is never offered to the collector, and the collector's path removes
//!   it WITH its blob;
//! - absent evidence reads as `None` -- the conservative strict route's
//!   signal --, never as a failure;
//! - the seal and the verified range work over the real transport: the
//!   seal is one streaming pass over the object (the native read
//!   session's verdicts at open), and the verified range pays ONE block,
//!   not the object (the counters are the witness).
//!
//! And the falsable question of the task, on the object store too: a
//! manifest of ANOTHER blob planted under a corrupted blob's name is
//! refused by its binding, before any byte.
//!
//! The lane is this suite's own: `HSP116_S3_CONTAINER` and
//! `HSP139_S3_CONTAINER` name the containers of the run, so the battery
//! never tramples another lane's server.

mod common;

use std::time::Duration;

use aws_sdk_s3::Client;
use aws_sdk_s3::primitives::ByteStream;
use hodei_hub::blob::{BlobStore, the_manifest_sidecar_name};
use hodei_hub::integrity_manifest::{self, IntegrityManifestError};
use hodei_hub_s3::{S3BackendProfile, S3BlobConfig, S3BlobStore};

/// The block size of the laboratory's manifests: the bound of the
/// amplification is expressed in blocks of this size.
const BLOCK_SIZE: u64 = 64 * 1024;

/// The object under test: 256 KiB, four whole blocks.
const OBJECT_LEN: u64 = 4 * BLOCK_SIZE;

/// The window under test: 4 KiB, a small range.
const RANGE_LEN: u64 = 4 * 1024;

/// A blob of another shape, for the forgeries: two blocks.
const OTHER_LEN: u64 = 2 * BLOCK_SIZE;

/// Deterministic content with a prime period, so every block carries a
/// different hash.
fn the_content_of(length: u64) -> Vec<u8> {
    (0..length).map(|index| (index % 251) as u8).collect()
}

/// A store over the LocalStack bench.
async fn a_localstack_store(bucket: &str) -> (Client, S3BlobStore) {
    let client = common::localstack::a_client().await;
    common::localstack::a_bucket(&client, bucket).await;
    let store = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(bucket)
            .with_profile(S3BackendProfile::Localstack)
            .with_part_size(5 * 1024 * 1024)
            .with_small_object_threshold(1024 * 1024),
    )
    .expect("the store opens");
    (client, store)
}

/// A store over the RustFS bench, same shape.
async fn a_rustfs_store(bucket: &str) -> (Client, S3BlobStore) {
    let client = common::rustfs::a_client().await;
    common::rustfs::a_bucket(&client, bucket).await;
    let store = S3BlobStore::new(
        client.clone(),
        S3BlobConfig::new(bucket)
            .with_profile(S3BackendProfile::Rustfs)
            .with_part_size(5 * 1024 * 1024)
            .with_small_object_threshold(1024 * 1024),
    )
    .expect("the store opens");
    (client, store)
}

// ---------------------------------------------------------------------------
// The sidecar convention on the object store
// ---------------------------------------------------------------------------

/// The sidecar lives in the SAME bucket by the store's convention, and
/// it dies by the same hand: put/get/remove round-trip, absent reads as
/// `None` (the strict route's signal, never a failure), a ghost removal
/// is peace, and a name that escapes the convention is refused on the
/// door, not written.
async fn the_sidecar_lives_by_the_store_convention(store: &S3BlobStore) {
    let digest = store
        .put(&the_content_of(OBJECT_LEN))
        .await
        .expect("the content is stored");
    let name = the_manifest_sidecar_name(&digest);
    let evidence = the_content_of(1024);

    store
        .put_sidecar(&name, &evidence)
        .await
        .expect("the sidecar is kept");
    let read = store
        .get_sidecar(&name)
        .await
        .expect("the sidecar is read");
    assert_eq!(read.as_deref(), Some(evidence.as_slice()));

    store
        .remove_sidecar(&name)
        .await
        .expect("the sidecar is removed");
    let gone = store
        .get_sidecar(&name)
        .await
        .expect("an absent sidecar reads as None");
    assert_eq!(gone, None, "absent evidence is the strict route's signal");

    // A ghost is already gone: the lifecycle's path does not care.
    store
        .remove_sidecar(&name)
        .await
        .expect("removing what is not there is peace");

    // A name that escapes the convention is refused, not written.
    for escape in ["../escape", "/absolute", "manifests/..", ""] {
        let answer = store.put_sidecar(escape, b"no").await;
        assert!(
            answer.is_err(),
            "the name {escape:?} is not of this store"
        );
        let answer = store.get_sidecar(escape).await;
        assert!(
            answer.is_err(),
            "the name {escape:?} is not read either"
        );
    }
}

// ---------------------------------------------------------------------------
// The seal and the verified range over the real transport
// ---------------------------------------------------------------------------

/// The seal is one streaming pass over the object and the verified range
/// pays ONE block: the counters are the witness (AC#3), on the object
/// store as on the file store.
async fn the_seal_and_the_verified_range_on_the_object_store(store: &S3BlobStore) {
    let content = the_content_of(OBJECT_LEN);
    let digest = store.put(&content).await.expect("the content is stored");

    let manifest = integrity_manifest::seal(store, &digest, OBJECT_LEN, BLOCK_SIZE)
        .await
        .expect("the seal only after the full verdicts");
    assert_eq!(manifest.total_length, OBJECT_LEN);
    assert_eq!(manifest.block_hashes.len(), 4);

    let window = integrity_manifest::the_verified_range(
        store,
        &digest,
        Some(OBJECT_LEN),
        0,
        RANGE_LEN,
    )
    .await
    .expect("the manifest range of a healthy object");
    assert_eq!(window.bytes, content[..RANGE_LEN as usize]);
    assert_eq!(window.blocks_in_object, 4);
    assert_eq!(window.blocks_read, 1);
    assert_eq!(window.source_bytes_read, BLOCK_SIZE);

    // A window at the edge of two blocks pays exactly the two blocks it
    // touches, and nothing else: the bound is the edges', not the
    // object's.
    let window = integrity_manifest::the_verified_range(
        store,
        &digest,
        Some(OBJECT_LEN),
        BLOCK_SIZE - 1,
        2,
    )
    .await
    .expect("the cross-block window");
    assert_eq!(
        window.bytes,
        content[(BLOCK_SIZE - 1) as usize..(BLOCK_SIZE + 1) as usize]
    );
    assert_eq!(window.blocks_read, 2);
    assert_eq!(window.source_bytes_read, 2 * BLOCK_SIZE);
}

// ---------------------------------------------------------------------------
// The mutations the object store can really hold
// ---------------------------------------------------------------------------

/// A same-size mutation of the object behind the store -- the raw
/// transport overwrites the CAS key with different content -- is a
/// refusal that names the block, for the window that touches it.
async fn a_mutated_object_is_refused_before_any_byte(
    store: &S3BlobStore,
    client: &Client,
    bucket: &str,
) {
    let content = the_content_of(OBJECT_LEN);
    let digest = store.put(&content).await.expect("the content is stored");
    integrity_manifest::seal(store, &digest, OBJECT_LEN, BLOCK_SIZE)
        .await
        .expect("the seal");

    // The raw overwrite: the same key, the same length, a different
    // body -- a byte of the third block flipped.
    let mut mutated = content.clone();
    let mid = (2 * BLOCK_SIZE + 128) as usize;
    mutated[mid] ^= 0xff;
    client
        .put_object()
        .bucket(bucket)
        .key(store.the_key_of(&digest))
        .body(ByteStream::from(mutated))
        .send()
        .await
        .expect("the raw overwrite lands");

    // The window that touches the mutated block refuses, and names it.
    let answer = integrity_manifest::the_verified_range(
        store,
        &digest,
        Some(OBJECT_LEN),
        2 * BLOCK_SIZE,
        RANGE_LEN,
    )
    .await;
    assert!(
        matches!(
            answer,
            Err(IntegrityManifestError::BlockCorrupted { index: 2, .. })
        ),
        "the mutated block is refused by its name: {answer:?}"
    );

    // And the window that does NOT touch it is served clean: the
    // declared limit of the route, not a hole -- the whole object's
    // verdict is the full read's job (the strict route, the scrub).
    let window = integrity_manifest::the_verified_range(
        store,
        &digest,
        Some(OBJECT_LEN),
        0,
        RANGE_LEN,
    )
    .await
    .expect("the untouched window is served");
    assert_eq!(window.bytes, content[..RANGE_LEN as usize]);
}

// ---------------------------------------------------------------------------
// The falsable question of the task, on the object store
// ---------------------------------------------------------------------------

/// "Can a manifest of ANOTHER blob vouch for a corrupted range?" NO:
/// the forger seals blob B, plants B's manifest under blob A's name,
/// and corrupts A behind the store. The binding -- the full digest and
/// the length the trusted metadata declares -- refuses before any byte.
async fn a_foreign_manifest_cannot_vouch_for_a_corrupted_object(
    store: &S3BlobStore,
    client: &Client,
    bucket: &str,
) {
    let content_a = the_content_of(OBJECT_LEN);
    let digest_a = store.put(&content_a).await.expect("blob A");
    let content_b = the_content_of(OTHER_LEN);
    let digest_b = store.put(&content_b).await.expect("blob B");
    let manifest_b = integrity_manifest::seal(store, &digest_b, OTHER_LEN, BLOCK_SIZE)
        .await
        .expect("B is sealed");

    // The corruption behind the store: same key, same length, other body.
    let mut corrupted = content_a.clone();
    let mid = (OBJECT_LEN / 2) as usize;
    corrupted[mid] ^= 0xff;
    client
        .put_object()
        .bucket(bucket)
        .key(store.the_key_of(&digest_a))
        .body(ByteStream::from(corrupted))
        .send()
        .await
        .expect("the raw overwrite lands");

    // The forgery: B's manifest under A's name.
    store
        .put_sidecar(&the_manifest_sidecar_name(&digest_a), &manifest_b.the_bytes())
        .await
        .expect("the planted sidecar");

    let answer = integrity_manifest::the_verified_range(
        store,
        &digest_a,
        Some(OBJECT_LEN),
        0,
        RANGE_LEN,
    )
    .await;
    assert!(
        matches!(answer, Err(IntegrityManifestError::BindingMismatch { .. })),
        "a foreign manifest is refused by its binding: {answer:?}"
    );
}

// ---------------------------------------------------------------------------
// The lifecycle: the evidence dies with its content
// ---------------------------------------------------------------------------

/// The collector's pass removes the sidecar WITH its blob: an orphan
/// evidence never outlives its content (and content without evidence
/// falls to the strict route -- fail-closed both ways).
async fn the_collector_takes_the_sidecar_with_its_blob(store: &S3BlobStore) {
    let digest = store
        .put(&the_content_of(OBJECT_LEN))
        .await
        .expect("the content is stored");
    integrity_manifest::seal(store, &digest, OBJECT_LEN, BLOCK_SIZE)
        .await
        .expect("the seal");
    let name = the_manifest_sidecar_name(&digest);
    let kept = store
        .get_sidecar(&name)
        .await
        .expect("the evidence is there");
    assert!(kept.is_some());

    let verdict = store
        .reclaimer()
        .expect("the store knows how to reclaim")
        .delete_if_older_than(&digest, Duration::ZERO)
        .await
        .expect("the collector's pass answers");
    assert!(
        matches!(verdict, hodei_hub::reclaim::Reclaimed::Deleted { .. }),
        "the blob with grace zero is collected: {verdict:?}"
    );
    assert!(
        !store.exists(&digest).await.expect("the store answers"),
        "the blob is gone"
    );
    let gone = store
        .get_sidecar(&name)
        .await
        .expect("the store answers");
    assert_eq!(gone, None, "the evidence died with its content");
}

// ---------------------------------------------------------------------------
// The benches: the same promises on both
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_manifest_consumption_on_localstack() {
    let bucket = common::localstack::a_unique_bucket("hsp417-sidecar");
    let (client, store) = a_localstack_store(&bucket).await;
    the_sidecar_lives_by_the_store_convention(&store).await;
    the_seal_and_the_verified_range_on_the_object_store(&store).await;
    a_mutated_object_is_refused_before_any_byte(&store, &client, &bucket).await;
    a_foreign_manifest_cannot_vouch_for_a_corrupted_object(&store, &client, &bucket).await;
    the_collector_takes_the_sidecar_with_its_blob(&store).await;
}

#[tokio::test]
async fn the_manifest_consumption_on_rustfs() {
    let bucket = common::rustfs::a_unique_bucket("hsp417-sidecar");
    let (client, store) = a_rustfs_store(&bucket).await;
    the_sidecar_lives_by_the_store_convention(&store).await;
    the_seal_and_the_verified_range_on_the_object_store(&store).await;
    a_mutated_object_is_refused_before_any_byte(&store, &client, &bucket).await;
    a_foreign_manifest_cannot_vouch_for_a_corrupted_object(&store, &client, &bucket).await;
    the_collector_takes_the_sidecar_with_its_blob(&store).await;
}
