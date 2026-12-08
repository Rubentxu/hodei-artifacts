//! The verification of a content settles it by its BYTES, in flight:
//! the object is never brought whole into the process.
//!
//! The witness is the same deterministic one the cold-resume suite uses:
//! this binary installs a counting `#[global_allocator]` and measures
//! the peak extra memory the process holds **during the verification of
//! a published object**. A verification that collects the object into
//! one buffer crosses the bound by its own size; one that consumes the
//! GET's body chunk by chunk stays under it.
//!
//! The counters of the read route are the second witness: the bytes a
//! verification materializes are counted where they are materialized,
//! and a verification that streams delivers none.

mod common;

// Only THIS binary carries the counting allocator: the other suites and
// the bench keep the system allocator untouched.
#[path = "common/memory_counter.rs"]
mod memory_counter;

use memory_counter::{SEQUENTIAL, begin, the_peak_extra};

use std::sync::Arc;

use hodei_evidence::ContentDigest;
use hodei_hub::blob::BlobStore;
use hodei_hub_s3::{S3BackendProfile, S3BlobConfig, S3BlobStore};

use common::conditional_double::{ConditionalDouble, Conditions};

/// The bucket every store of this file names; the double serves any.
const THE_BUCKET: &str = "verification-bucket";

/// The content that is verified: 16 MiB, far above the bound the
/// verification has to stay under.
const THE_CONTENT: usize = 16 * 1024 * 1024;

/// The extra memory the verification may hold at once: a fraction of
/// the object, and of the transport's own buffers.
const THE_BOUND: usize = 4 * 1024 * 1024;

/// Distinguishable content.
fn the_content(seed: u8, length: usize) -> Vec<u8> {
    (0..length)
        .map(|offset| {
            seed.wrapping_add(offset as u8)
                .wrapping_mul(31)
                .wrapping_add(7)
        })
        .collect()
}

/// A store over the double with the given profile.
async fn the_store(double: &Arc<ConditionalDouble>, profile: S3BackendProfile) -> S3BlobStore {
    let client = double.client().await;
    S3BlobStore::new(client, S3BlobConfig::new(THE_BUCKET).with_profile(profile))
        .expect("the store opens over the double")
}

/// The verification of a published content hashes its bytes in flight
/// and never brings the object into the process: the memory the
/// verification holds stays a fraction of the content, and the read
/// route materializes no bytes at all.
#[tokio::test]
async fn the_verification_hashes_the_bytes_in_flight_and_materializes_nothing() {
    // The counting allocator is one counter for the whole process: the
    // window of this test never overlaps with another one's.
    let _guard = SEQUENTIAL.lock().await;
    let double = ConditionalDouble::with_conditions(Conditions::Honored);
    let store = the_store(&double, S3BackendProfile::Localstack).await;
    let content = the_content(73, THE_CONTENT);
    let digest = ContentDigest::of_bytes(&content);

    // The content is published before the window opens: everything the
    // publication allocated is the baseline the window is rebased on.
    store.put(&content).await.expect("the content is published");
    let before = store.the_read_route_snapshot();

    // The window: the verification of the content, and nothing else.
    begin();
    store.verify(&digest).await.expect("the content verifies");
    let peak = the_peak_extra();

    assert!(
        peak < THE_BOUND,
        "the verification of a {THE_CONTENT} byte content held {peak} bytes at once: \
         the object was not streamed"
    );
    let after = store.the_read_route_snapshot();
    assert_eq!(
        after.bytes_served - before.bytes_served,
        0,
        "the verification materialized no bytes: {:?} -> {:?}",
        before,
        after
    );
    assert_eq!(
        after.gets - before.gets,
        1,
        "the verification read the content once: {:?} -> {:?}",
        before,
        after
    );
    assert_eq!(
        after.integrity_failures - before.integrity_failures,
        0,
        "the content that is there raises no integrity verdict: {:?} -> {:?}",
        before,
        after
    );
}
