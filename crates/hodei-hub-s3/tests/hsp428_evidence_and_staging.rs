//! What a publication settles on, and what it keeps.
//!
//! Two questions, both asked against the in-process loopback double so
//! every case is deterministic and no container is needed:
//!
//! - Can a collision or an unanswered write be settled as "the content
//!   is there" by the stamp the PROVIDER left? The stamp is what the
//!   server wrote about the object; a backend that keeps it across a
//!   silent content change keeps a lie. Only the bytes settle it.
//! - Does the staging object outlive a publication that has no
//!   terminal verdict? A publication whose fate is unknown keeps the
//!   material the reconciliation needs, and the cleanup of a completed
//!   publication is a result of its own: it never changes the
//!   publication's verdict.

mod common;

use std::sync::Arc;

use hodei_evidence::ContentDigest;
use hodei_hub::blob::{BlobError, BlobStore, CommitExpectation};
use hodei_hub_s3::{S3BackendProfile, S3BlobConfig, S3BlobStore};

use common::conditional_double::{ConditionalDouble, Conditions};

/// The bucket every store of this file names; the double serves any.
const THE_BUCKET: &str = "evidence-bucket";

/// Distinguishable content, different per case through the seed.
fn the_content(seed: u8, length: usize) -> Vec<u8> {
    (0..length)
        .map(|offset| {
            seed.wrapping_add(offset as u8)
                .wrapping_mul(31)
                .wrapping_add(7)
        })
        .collect()
}

/// The CAS key the store computes for a digest, so the cases can plant
/// occupants and read the double's state under the same name.
fn the_key_of(digest: &ContentDigest) -> String {
    let hex = &digest.value;
    format!("blobs/{}/{}/{}", &hex[..2], &hex[2..4], hex)
}

/// A store over the double with the given profile: the profile decides
/// what the store sends and what it believes, never the vendor name.
async fn the_store(double: &Arc<ConditionalDouble>, profile: S3BackendProfile) -> S3BlobStore {
    let client = double.client().await;
    S3BlobStore::new(client, S3BlobConfig::new(THE_BUCKET).with_profile(profile))
        .expect("the store opens over the double")
}

/// Plants an occupant at the CAS key of `digest`: bytes of another
/// content, stamped with the other content's digest, exactly as a
/// foreign writer would leave them.
async fn plant_a_foreign_occupant(double: &Arc<ConditionalDouble>, digest: &ContentDigest) {
    let other = the_content(digest.value.as_bytes()[0].wrapping_add(211), 4096);
    let stamp = ContentDigest::of_bytes(&other);
    let client = double.client().await;
    client
        .put_object()
        .bucket(THE_BUCKET)
        .key(the_key_of(digest))
        .metadata("hodei-sha256", stamp.value.clone())
        .body(aws_sdk_s3::primitives::ByteStream::from(other))
        .send()
        .await
        .expect("the foreign occupant is planted");
}

/// Publishes the content through the staging route: the session holds
/// no copy of it by the time the publication settles, so whatever
/// settles the destination has to look at the bytes.
async fn publish_through_the_staging(
    store: &S3BlobStore,
    content: &[u8],
) -> Result<ContentDigest, BlobError> {
    let mut session = store.begin().await.expect("the staging session opens");
    session.append(content).await.expect("the bytes enter");
    session.commit(CommitExpectation::of(content)).await
}

/// A stamp that survives a silent content change does not vouch for the
/// bytes: the publication that arrives holding no copy of the content
/// settles the destination by its bytes, finds the corruption, repairs
/// it and never presents it as a deduplication.
#[tokio::test]
async fn a_stamp_that_survives_a_corruption_does_not_settle_a_publication() {
    let double = ConditionalDouble::with_conditions(Conditions::Honored);
    let store = the_store(&double, S3BackendProfile::Localstack).await;
    let content = the_content(59, 2 * 1024 * 1024);
    let digest = ContentDigest::of_bytes(&content);

    // The first publication leaves the content at its key, stamped with
    // its own digest.
    store
        .put(&content)
        .await
        .expect("the first publication lands");
    // The body is corrupted and the stamp survives it whole: exactly
    // what a backend that keeps its user metadata across a silent
    // content change serves.
    assert!(
        double.corrupt_the_body(THE_BUCKET, &the_key_of(&digest)),
        "the body to corrupt was at its key"
    );

    // The second publication carries the same content and holds no
    // bytes in hand: the destination has to be looked at, and what it
    // says about itself names this very content.
    let published = publish_through_the_staging(&store, &content)
        .await
        .expect("the publication converges");
    assert_eq!(published, digest, "the identity is the content's");

    // The verdict is the repair, never the deduplication: the stamp
    // did not stand in for the bytes.
    let settlements = store.the_settlement_snapshot();
    assert_eq!(
        settlements.settled_repaired, 1,
        "the occupant that was not the content was repaired: {settlements:?}"
    );
    assert_eq!(
        settlements.settled_deduplicated, 0,
        "the corrupt occupant was never presented as a deduplication: {settlements:?}"
    );
    let served = double
        .current_bytes(THE_BUCKET, &the_key_of(&digest))
        .expect("the content is at its key");
    assert_eq!(
        served, content,
        "the corrupted occupant was repaired, not accepted"
    );
}

/// A publication whose fate is unknown keeps its staging: the material
/// the reconciliation needs is still there, and the reaper closes it
/// when nobody reconciles it.
#[tokio::test]
async fn the_staging_survives_a_publication_without_a_terminal_verdict() {
    let double = ConditionalDouble::with_conditions(Conditions::Honored);
    let store = the_store(&double, S3BackendProfile::Localstack).await;
    let content = the_content(61, 2 * 1024 * 1024);
    let digest = ContentDigest::of_bytes(&content);

    // Something else holds the key, so the publication's copy is
    // refused and the destination has to be looked at.
    plant_a_foreign_occupant(&double, &digest).await;

    let mut session = store.begin().await.expect("the staging session opens");
    session.append(&content).await.expect("the bytes enter");
    // The store cannot look at the destination: the look is refused.
    double.refuse_the_next_reads(4);
    let error = session
        .commit(CommitExpectation::of(&content))
        .await
        .expect_err("the publication has no terminal verdict");
    assert!(
        matches!(error, BlobError::Unavailable(_)),
        "the publication that could not be settled is the store's unavailability, \
         not a verdict about the content: {error:?}"
    );
    assert!(
        double.refused_reads() >= 1,
        "the look the settlement needed was refused: {} reads refused",
        double.refused_reads()
    );

    // The staging is still there: it is what the reconciliation -- or
    // the reaper -- needs.
    let stagings = double.staging_objects(THE_BUCKET);
    assert_eq!(
        stagings.len(),
        1,
        "the staging outlives a publication with no terminal verdict: {stagings:?}"
    );
}

/// A publication that reached its terminal verdict drops its staging:
/// the leftover the collector never sees is closed by the publication
/// itself.
#[tokio::test]
async fn the_staging_is_dropped_when_the_publication_reaches_its_verdict() {
    let double = ConditionalDouble::with_conditions(Conditions::Honored);
    let store = the_store(&double, S3BackendProfile::Localstack).await;
    let content = the_content(63, 2 * 1024 * 1024);
    let digest = ContentDigest::of_bytes(&content);

    let published = publish_through_the_staging(&store, &content)
        .await
        .expect("the publication converges");
    assert_eq!(published, digest, "the identity is the content's");

    assert!(
        double.staging_objects(THE_BUCKET).is_empty(),
        "the staging of a completed publication is dropped: {:?}",
        double.staging_objects(THE_BUCKET)
    );
}

/// The cleanup of the staging is a result of its OWN: a staging that
/// could not be dropped does not turn a publication that completed
/// into a failure, and the failure of the cleanup is counted apart from
/// the publication it followed.
#[tokio::test]
async fn a_failed_staging_cleanup_leaves_the_publication_verdict_untouched() {
    let double = ConditionalDouble::with_conditions(Conditions::Honored);
    let store = the_store(&double, S3BackendProfile::Localstack).await;
    let content = the_content(67, 2 * 1024 * 1024);
    let digest = ContentDigest::of_bytes(&content);

    let mut session = store.begin().await.expect("the staging session opens");
    session.append(&content).await.expect("the bytes enter");
    // The deletion of the staging is refused: the cleanup fails on its
    // own, after the publication already completed.
    double.refuse_the_next_deletes(4);
    let published = session
        .commit(CommitExpectation::of(&content))
        .await
        .expect("the publication that completed stays completed");
    assert_eq!(published, digest, "the identity is the content's");
    assert!(
        double.refused_deletes() >= 1,
        "the cleanup was attempted and refused: {} deletions refused",
        double.refused_deletes()
    );

    // The staging that stayed is the reaper's business, not the
    // publication's failure.
    assert_eq!(
        double.staging_objects(THE_BUCKET).len(),
        1,
        "the staging that could not be dropped is still there"
    );
    // And the content is where the publication put it.
    let served = double
        .current_bytes(THE_BUCKET, &the_key_of(&digest))
        .expect("the content is at its key");
    assert_eq!(served, content, "the published content is intact");
}
