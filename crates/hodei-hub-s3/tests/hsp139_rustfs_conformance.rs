//! The conformance of the S3 backend against a **real** S3 server (HSP-139).
//!
//! The HSP-116 series pinned the contract against LocalStack. This file does not
//! rewrite that contract: it **applies** it against RustFS, a real S3
//! server in Rust pinned by image digest. The battery --AC1
//! concurrency and retry with the lost response, AC2 honest conditional
//! write over a corrupt pre-existing object, AC3 multipart boundaries
//! and reaping of orphaned staging, AC4 measured capabilities report--
//! lives in `common::conformity` and runs identically against both
//! benches: what is claimed of the emulator has to be true of the
//! real server, and the report verdicts carry the version note of
//! this image.
//!
//! What is deliberately **not** pretended: >5 GiB is not promised in the
//! product nor fits on this machine's bench with room to spare; the limit
//! that is tested is the one the code declares and the one the deployer
//! can ask for. The AC4 report leaves it written down.

mod common;

use aws_sdk_s3::Client;
use aws_sdk_s3::error::ProvideErrorMetadata;
use aws_sdk_s3::primitives::ByteStream;
use hodei_hub::blob::BlobStore;
use hodei_hub::reclaim::{ConditionalOutcome, VersionMarker};
use hodei_hub_s3::{CapabilityState, S3BackendProfile, S3Capabilities, S3Operation};

/// AC1: concurrent publishers of the same digest converge to one
/// intact object and a single reference.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_publishers_of_one_digest_converge_to_one_intact_object() {
    let bucket = common::rustfs::a_unique_bucket("ac1-conc");
    let client = common::rustfs::a_client().await;
    common::rustfs::a_bucket(&client, &bucket).await;
    common::conformity::ac1_concurrent_publishers(&client, &bucket).await;
}

/// AC1 (hard half): the retry after a lost response publishes
/// the same object only once.
#[tokio::test]
async fn a_retry_after_a_lost_ack_publishes_the_same_object_once() {
    let bucket = common::rustfs::a_unique_bucket("ac1-retry");
    let client = common::rustfs::a_client().await;
    common::rustfs::a_bucket(&client, &bucket).await;
    common::conformity::ac1_lost_ack_retry(&client, &bucket).await;
}

/// AC2: a corrupt pre-existing blob is not presented as a
/// valid deduplication -- it is called corrupt and repaired.
#[tokio::test]
async fn a_preexisting_corrupt_blob_is_never_presented_as_a_valid_dedupe() {
    let bucket = common::rustfs::a_unique_bucket("ac2-cond");
    let client = common::rustfs::a_client().await;
    common::rustfs::a_bucket(&client, &bucket).await;
    common::conformity::ac2_corrupt_is_never_dedupe(&client, &bucket).await;
}

/// AC2 (session half): the conditional publish of the session
/// honestly deduplicates over an already existing good object.
#[tokio::test]
async fn the_session_publish_dedupes_honestly_over_an_existing_object() {
    let bucket = common::rustfs::a_unique_bucket("ac2-session");
    let client = common::rustfs::a_client().await;
    common::rustfs::a_bucket(&client, &bucket).await;
    common::conformity::ac2_session_dedupes(&client, &bucket).await;
}

/// AC3: multipart at the minimum-part boundary and abort without a trace.
#[tokio::test]
async fn multipart_at_the_frontier_and_abort_leaves_no_trace() {
    let bucket = common::rustfs::a_unique_bucket("ac3-multipart");
    let client = common::rustfs::a_client().await;
    common::rustfs::a_bucket(&client, &bucket).await;
    common::conformity::ac3_multipart_and_abort(&client, &bucket).await;
}

/// AC3 (GC half): the reaping aborts its own orphans, respects
/// the live ones and does not touch foreign keys.
#[tokio::test]
async fn the_staging_reaper_aborts_orphans_and_spares_foreign_keys() {
    let bucket = common::rustfs::a_unique_bucket("ac3-reaper");
    let client = common::rustfs::a_client().await;
    common::rustfs::a_bucket(&client, &bucket).await;
    common::conformity::ac3_staging_reaper(&client, &bucket).await;
}

/// AC4: the capabilities report, measured against this version of
/// RustFS. Each line comes from a real call to the server of this
/// run; the assertions pin what the product needs.
#[tokio::test]
async fn the_capability_report_is_measured_not_assumed() {
    let bucket = common::rustfs::a_unique_bucket("ac4-report");
    let client = common::rustfs::a_client().await;
    common::rustfs::a_bucket(&client, &bucket).await;
    for line in common::conformity::ac4_capability_report(&client, &bucket).await {
        println!("CAPACIDAD [{}] {line}", common::rustfs::VERSION_NOTE);
    }
}

/// The parity suite of HSP-116, applied without touch-ups to the real
/// server: the literal of the statement ("apply the existing contract
/// suite ... to a real S3 server").
#[tokio::test]
async fn the_parity_suite_runs_against_the_real_server() {
    let bucket = common::rustfs::a_unique_bucket("parity");
    let store = common::rustfs::a_store(&bucket).await;
    common::the_suite(&store).await;
    // The restart, too: the state lives in the server, not in the
    // client -- a new store over the same bucket finds again the
    // content published by the previous one.
    let bytes = common::the_bytes();
    let digest = store.put(&bytes).await.expect("publicado");
    drop(store);
    let reopened = common::rustfs::a_store(&bucket).await;
    reopened.verify(&digest).await.expect("revive en el real");
    assert_eq!(reopened.get(&digest).await.expect("y se lee"), bytes);
}

// -- The measured capabilities of this bench --
//
// The conditional family of the collector -- the deletion conditioned on
// the mark of a version, the copy conditioned on the mark of its
// source and the mark itself -- is what the store needs to release a
// blob and prove it released the right one. These measurements are the
// evidence the declared matrix of the profile is written from: what is
// measured here is declared `observed`, and what is not measured here
// stays `unknown`.

/// A mark that cannot be the mark of any object: an ETag of zeros,
/// quoted the way the server quotes the ones it serves.
const A_FOREIGN_MARK: &str = "\"00000000000000000000000000000000\"";

/// The error code of an SDK error, for the probes.
fn the_code(error: &aws_sdk_s3::error::SdkError<impl ProvideErrorMetadata>) -> Option<String> {
    ProvideErrorMetadata::code(error).map(str::to_string)
}

/// The mark of the current version of an object: the ETag the server
/// serves for it, which is what a condition is built on.
async fn the_mark_of(client: &Client, bucket: &str, key: &str) -> String {
    let head = client
        .head_object()
        .bucket(bucket)
        .key(key)
        .send()
        .await
        .expect("the object has a head");
    head.e_tag()
        .expect("the server serves a mark for the object")
        .to_string()
}

/// Whether an object is still in the bucket.
async fn the_object_is_there(client: &Client, bucket: &str, key: &str) -> bool {
    client
        .head_object()
        .bucket(bucket)
        .key(key)
        .send()
        .await
        .is_ok()
}

/// The conditional delete: the server honours the mark it is given.
///
/// The deletion of a marked version is what the collector of the
/// product does: it deletes with `If-Match` and believes the answer
/// only if the server refuses to delete a version it did not mark.
/// Both halves are measured here against the pinned bench -- a foreign
/// mark is refused with `412` and the object stays, and the object's
/// own mark deletes it.
#[tokio::test]
async fn the_conditional_delete_dies_only_on_the_marked_version() {
    let bucket = common::rustfs::a_unique_bucket("cond-delete");
    let client = common::rustfs::a_client().await;
    common::rustfs::a_bucket(&client, &bucket).await;

    let key = "blobs/probe/conditional-delete";
    client
        .put_object()
        .bucket(&bucket)
        .key(key)
        .body(ByteStream::from(b"the bytes the mark identifies".to_vec()))
        .send()
        .await
        .expect("the object enters the bucket");
    let mark = the_mark_of(&client, &bucket, key).await;

    // A mark that is not the object's: the server refuses the deletion
    // and nothing is deleted.
    let refused = client
        .delete_object()
        .bucket(&bucket)
        .key(key)
        .if_match(A_FOREIGN_MARK)
        .send()
        .await;
    let error = refused.expect_err("a foreign mark does not delete");
    assert_eq!(
        the_code(&error).as_deref(),
        Some("PreconditionFailed"),
        "the bench refuses the deletion with a foreign mark: {error}"
    );
    assert!(
        the_object_is_there(&client, &bucket, key).await,
        "the refused deletion left the object where it was"
    );

    // The object's own mark: the deletion happens.
    client
        .delete_object()
        .bucket(&bucket)
        .key(key)
        .if_match(mark.clone())
        .send()
        .await
        .expect("the marked deletion happens");
    assert!(
        !the_object_is_there(&client, &bucket, key).await,
        "the marked version is gone"
    );

    // The bench honours the condition, and the declaration says so.
    assert_eq!(
        S3Capabilities::for_profile(S3BackendProfile::Rustfs).state(S3Operation::ConditionalDelete),
        CapabilityState::Observed,
        "the bench honours the conditional delete: the declaration says so"
    );
}

/// The conditional copy: the copy moves the marked source version, or
/// nothing at all.
///
/// The quarantine of the collector is built on this condition: the
/// bytes that are preserved under a new name are the ones the pass
/// marked, and a source that changed in between is not copied under a
/// name that claims it is.
#[tokio::test]
async fn the_conditional_copy_moves_the_marked_source_or_nothing() {
    let bucket = common::rustfs::a_unique_bucket("cond-copy");
    let client = common::rustfs::a_client().await;
    common::rustfs::a_bucket(&client, &bucket).await;

    let source = "blobs/probe/copy-source";
    let destination = "blobs/probe/copy-destination";
    client
        .put_object()
        .bucket(&bucket)
        .key(source)
        .body(ByteStream::from(b"the source version".to_vec()))
        .send()
        .await
        .expect("the source enters the bucket");
    let mark = the_mark_of(&client, &bucket, source).await;

    // A foreign mark: the copy is refused and the destination is never
    // created.
    let refused = client
        .copy_object()
        .bucket(&bucket)
        .key(destination)
        .copy_source(format!("{bucket}/{source}"))
        .copy_source_if_match(A_FOREIGN_MARK)
        .send()
        .await;
    let error = refused.expect_err("a foreign mark does not copy");
    assert_eq!(
        the_code(&error).as_deref(),
        Some("PreconditionFailed"),
        "the bench refuses the copy of a source it did not mark: {error}"
    );
    assert!(
        !the_object_is_there(&client, &bucket, destination).await,
        "the refused copy created nothing"
    );

    // The source's own mark: the copy happens.
    client
        .copy_object()
        .bucket(&bucket)
        .key(destination)
        .copy_source(format!("{bucket}/{source}"))
        .copy_source_if_match(mark.clone())
        .send()
        .await
        .expect("the marked copy happens");
    assert!(
        the_object_is_there(&client, &bucket, destination).await,
        "the marked source was copied"
    );

    // The bench honours the condition, and the declaration says so.
    assert_eq!(
        S3Capabilities::for_profile(S3BackendProfile::Rustfs)
            .state(S3Operation::ConditionalCopySource),
        CapabilityState::Observed,
        "the bench honours the conditional copy of the source: the declaration says so"
    );
}

/// The version mark: the server serves a mark for every object, and
/// the mark moves with the bytes.
///
/// The mark is what the collector conditions on: a mark that does not
/// exist, or that does not move with the version, would make the
/// condition meaningless -- it would claim to identify a version it
/// cannot tell apart from another one.
#[tokio::test]
async fn the_version_mark_is_the_etag_of_the_bytes() {
    let bucket = common::rustfs::a_unique_bucket("version-mark");
    let client = common::rustfs::a_client().await;
    common::rustfs::a_bucket(&client, &bucket).await;

    let key = "blobs/probe/version-mark";
    client
        .put_object()
        .bucket(&bucket)
        .key(key)
        .body(ByteStream::from(b"the first version".to_vec()))
        .send()
        .await
        .expect("the first version enters the bucket");
    let first = the_mark_of(&client, &bucket, key).await;
    assert!(
        !first.trim().is_empty(),
        "the mark of an object is not empty"
    );

    // The same bytes under the same key: the same mark. A mark that
    // changed with every write would refuse a deletion of the version
    // it was taken from.
    client
        .put_object()
        .bucket(&bucket)
        .key(key)
        .body(ByteStream::from(b"the first version".to_vec()))
        .send()
        .await
        .expect("the same bytes are written again");
    assert_eq!(
        the_mark_of(&client, &bucket, key).await,
        first,
        "the same bytes carry the same mark"
    );

    // Other bytes under the same key: another mark. This is what makes
    // the condition mean "this version".
    client
        .put_object()
        .bucket(&bucket)
        .key(key)
        .body(ByteStream::from(b"another version".to_vec()))
        .send()
        .await
        .expect("the other version enters the bucket");
    let second = the_mark_of(&client, &bucket, key).await;
    assert_ne!(
        second, first,
        "the mark moves with the bytes: otherwise the condition would \
         not identify a version"
    );

    // The bench serves a mark, and the declaration says so.
    assert_eq!(
        S3Capabilities::for_profile(S3BackendProfile::Rustfs).state(S3Operation::VersionMarker),
        CapabilityState::Observed,
        "the bench serves a mark that identifies the version: the declaration says so"
    );
}

/// The product's own conditional path against the bench: the store
/// that declares this profile reads the mark, deletes only the marked
/// version and refuses the foreign one.
///
/// The collector of the service does exactly this; measuring it here
/// is what allows the declared matrix to say the profile supports it.
#[tokio::test]
async fn the_stores_conditional_delete_touches_only_the_marked_version() {
    let bucket = common::rustfs::a_unique_bucket("store-cond");
    let store = common::rustfs::a_store(&bucket).await;
    let conditional = store
        .conditional()
        .expect("the store answers the question of the collector");
    assert!(
        conditional.supports_conditional_delete(),
        "the declared profile of this bench supports the conditional delete"
    );

    let bytes = b"the bytes the collector marks".to_vec();
    let digest = store.put(&bytes).await.expect("the content is published");
    let mark = conditional
        .head_marker(&digest)
        .await
        .expect("the mark is read")
        .expect("the mark exists");

    // A foreign mark: the store touches nothing and says so.
    let foreign = VersionMarker {
        key: mark.key.clone(),
        marker: A_FOREIGN_MARK.to_string(),
        length: mark.length,
    };
    assert_eq!(
        conditional
            .delete_if_untouched(&digest, &foreign)
            .await
            .expect("the foreign mark is answered"),
        ConditionalOutcome::NotApplied,
        "a version that is not the marked one is not deleted"
    );
    assert!(
        store
            .exists(&digest)
            .await
            .expect("the content is asked for"),
        "the refused deletion left the content where it was"
    );

    // The own mark: the deletion happens.
    assert_eq!(
        conditional
            .delete_if_untouched(&digest, &mark)
            .await
            .expect("the marked deletion is answered"),
        ConditionalOutcome::Applied {
            length: mark.length
        },
        "the marked version is deleted"
    );
    assert!(
        !store
            .exists(&digest)
            .await
            .expect("the content is asked for"),
        "the marked version is gone"
    );
}

/// What the battery does NOT measure stays undeclared: the two
/// conditions of the multipart complete and of the copy's destination
/// have no measurement behind them, and a state nobody measured is
/// not a state the store may rely on.
#[test]
fn the_conditions_without_a_measurement_stay_unknown() {
    let matrix = S3Capabilities::for_profile(S3BackendProfile::Rustfs);
    for operation in [
        S3Operation::ConditionalMultipartComplete,
        S3Operation::ConditionalCopyDestination,
    ] {
        assert_eq!(
            matrix.state(operation),
            CapabilityState::Unknown,
            "nothing measured {operation} against this bench: it stays undeclared"
        );
    }
}
