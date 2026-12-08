//! The accounting of the staging cleanup: the cleanup of a publication
//! is a result of its own, and it is counted apart from the publication
//! it followed.
//!
//! A staging that could not be dropped is not a failed publication: the
//! publication's verdict stands, and the failure is counted where it
//! happened -- in the cleanup, not in the publication.

mod common;

use std::sync::Arc;

use hodei_hub::blob::{BlobStore, CommitExpectation};
use hodei_hub_s3::{S3BackendProfile, S3BlobConfig, S3BlobStore};

use common::conditional_double::{ConditionalDouble, Conditions};

/// The bucket every store of this file names; the double serves any.
const THE_BUCKET: &str = "cleanup-bucket";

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

/// The cleanup of the staging is counted apart from the publication: a
/// drop that happened and a drop that failed are two different results,
/// and neither of them is the publication's.
#[tokio::test]
async fn the_staging_cleanup_is_counted_apart_from_the_publication() {
    let double = ConditionalDouble::with_conditions(Conditions::Honored);
    let store = the_store(&double, S3BackendProfile::Localstack).await;
    let content = the_content(79, 2 * 1024 * 1024);

    // The first publication drops its staging: the cleanup happened.
    let mut session = store.begin().await.expect("the staging session opens");
    session.append(&content).await.expect("the bytes enter");
    session
        .commit(CommitExpectation::of(&content))
        .await
        .expect("the publication converges");
    let after_the_drop = store.the_staging_cleanup_snapshot();
    assert_eq!(
        after_the_drop.dropped, 1,
        "the drop is counted: {after_the_drop:?}"
    );
    assert_eq!(
        after_the_drop.failed, 0,
        "the drop did not fail: {after_the_drop:?}"
    );

    // The second publication cannot drop its staging: the deletion is
    // refused, and the cleanup fails on its own.
    let mut session = store.begin().await.expect("the staging session opens");
    session.append(&content).await.expect("the bytes enter");
    double.refuse_the_next_deletes(4);
    session
        .commit(CommitExpectation::of(&content))
        .await
        .expect("the publication that completed stays completed");
    let after_the_failure = store.the_staging_cleanup_snapshot();
    assert_eq!(
        after_the_failure.dropped, 1,
        "the first drop is still the only one: {after_the_failure:?}"
    );
    assert_eq!(
        after_the_failure.failed, 1,
        "the failure of the cleanup is counted: {after_the_failure:?}"
    );
    assert!(
        double.refused_deletes() >= 1,
        "the deletion was attempted and refused: {} deletions refused",
        double.refused_deletes()
    );
}
