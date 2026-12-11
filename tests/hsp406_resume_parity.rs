//! HSP-406 — the session registry's parity of the cold resume: the
//! ambiguous ACK reconciled **by the journal**, and a cancellation that
//! cleans **only its own resources**.
//!
//! The slice under test is the one a lost answer and a `DELETE` walk:
//! [`UploadRegistry`], the shared [`SessionJournal`] and the real
//! [`FileBlobStore`]. No server, no wire — the same seams the
//! `hsp201` battery uses, exercising the cases that battery leaves
//! open.
//!
//! - **AC2** — the ACK of a close is lost after the blob was published:
//!   the retry does not double-publish and does not guess from the
//!   blob's existence; the retry is answered 503 (the session EXISTS for
//!   the authority), and the TTL sweep reconciles the journal without
//!   publishing anything. The blob space holds exactly one publication.
//! - **AC3** — cancelling a session aborts its own staging and closes
//!   its own authority; the session of another writer survives intact
//!   (staging and authority) and commits; the collector's ladder stays
//!   where it was: a fresh blob is refused as fresh, never reclaimed by
//!   a cancellation.

use std::sync::Arc;
use std::time::Duration;

use hodei_artifacts_api::oci::session_journal::{MemoryJournal, SessionJournal};
use hodei_artifacts_api::oci::uploads::{Advance, UploadRegistry};
use hodei_artifacts_api::quota::{QuotaGate, QuotaLimits};
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{BlobStore, CommitExpectation, FileBlobStore};
use hodei_hub::reclaim::{BlobReclaim, Reclaimed};

/// Private quota metadata does not change public record literals or staging
/// handles, and survives offset updates and closure in the same journal entry.
#[tokio::test]
async fn journal_quota_bindings_preserve_legacy_records_and_handles() {
    use hodei_artifacts_api::oci::session_journal::SessionRecord;

    let journal = MemoryJournal::new();
    let legacy = SessionRecord {
        id: "legacy".into(),
        account: "acme".into(),
        repository: "releases".into(),
        offset: 0,
        handle: "opaque-staging-handle".into(),
        version: 0,
        closed: false,
        touched_at_millis: 100,
    };
    journal.open(&legacy).await.unwrap();
    assert_eq!(journal.get(&legacy.id).await.unwrap(), Some(legacy.clone()));
    assert_eq!(journal.quota_ticket(&legacy.id).await.unwrap(), None);

    let record = SessionRecord {
        id: "bound".into(),
        ..legacy
    };
    journal
        .open_with_quota(&record, Some("original-ticket"))
        .await
        .unwrap();
    assert_eq!(journal.get(&record.id).await.unwrap(), Some(record.clone()));
    journal.advance(&record.id, 0, 10, 200).await.unwrap();
    journal.close(&record.id).await.unwrap();
    assert_eq!(
        journal.quota_ticket(&record.id).await.unwrap().as_deref(),
        Some("original-ticket")
    );
    let after = journal.get(&record.id).await.unwrap().unwrap();
    assert_eq!(after.handle, record.handle);
    assert_eq!(after.offset, 10);
    assert!(after.closed);
    assert!(
        journal
            .open_with_quota(&record, Some("replacement-ticket"))
            .await
            .is_err()
    );
    assert_eq!(
        journal.quota_ticket(&record.id).await.unwrap().as_deref(),
        Some("original-ticket")
    );
}

/// The content of an upload: deterministic and distinguishable.
fn the_content(seed: u8) -> Vec<u8> {
    (0u16..64_000)
        .map(|value| ((value as u8).wrapping_add(seed)) % 251)
        .collect()
}

/// The gate of a deployment without limits: this suite tests the
/// sessions, not the quotas.
fn the_gate() -> QuotaGate {
    QuotaGate::shaping(QuotaLimits::default())
}

async fn an_unlimited_ticket(account: &str) -> hodei_artifacts_api::quota::QuotaTicket {
    the_gate()
        .begin(account, None)
        .await
        .expect("an unlimited gate admits everything")
}

fn the_digest_of(content: &[u8]) -> ContentDigest {
    ContentDigest::of_bytes(content)
}

/// AC2 — the close published the blob and its ACK to the journal was
/// lost: the retry is answered 503 (the session exists for the
/// authority; the consumed staging cannot be resumed, and a 404 would
/// lie about it), the publication is exactly one, and the sweep
/// reconciles the authority without publishing anything.
#[tokio::test]
async fn a_lost_ack_is_reconciled_by_the_journal_without_double_publication() {
    let root = tempfile::tempdir().expect("a scratch root");
    let store = Arc::new(FileBlobStore::new(root.path()).expect("the file store"));
    let journal: Arc<dyn SessionJournal> = Arc::new(MemoryJournal::new());
    let replica_a =
        UploadRegistry::with_journal(Duration::from_secs(3600), 8, Arc::clone(&journal));
    // The retry lands on "another replica": the same authority, no seat.
    let replica_b =
        UploadRegistry::with_journal(Duration::from_secs(3600), 8, Arc::clone(&journal));

    let content = the_content(7);
    let digest = the_digest_of(&content);

    // The first close: the writer publishes through the commit, and the
    // process loses the answer before the journal's close is recorded.
    // What survives: the blob (published, verified), the authority (open,
    // at the declared offset) and a staging the commit consumed.
    let id = {
        let writer = store.begin().await.expect("a writer");
        let session = replica_a
            .open(
                "acme",
                "releases",
                writer,
                an_unlimited_ticket("acme").await,
            )
            .await
            .expect("the session opens");
        let id = session.lock().await.the_id().to_string();
        drop(session);
        // The `PATCH`es, through the registry: the writer released at
        // open is revived here, the bytes go to the staging, the
        // authority admits the durable offset.
        write_and_advance(&replica_a, &store, "acme", "releases", &id, 0, &content).await;
        // The close, minus the wire: the revived writer publishes. What
        // the registry never does here is the journal's close: that is
        // the lost ACK.
        let shared = replica_a
            .find_or_resume("acme", "releases", &id, store.as_ref(), &the_gate())
            .await
            .expect("the journal answers")
            .expect("the session is of this scope");
        let published = {
            let mut session = shared.lock().await;
            let (writer, _ticket) = session
                .the_writer_and_ticket()
                .expect("the closing writer is revived");
            writer
                .commit(CommitExpectation {
                    digest: digest.clone(),
                    length: content.len() as u64,
                })
                .await
                .expect("the first close publishes")
        };
        assert_eq!(published, digest);
        // The ACK is lost: the local seat goes, the authority stays open.
        // This is exactly what `close_upload` does when the journal did
        // not answer after the commit.
        replica_a.remove(&id);
        id
    };

    // The authority still holds the session open at the declared offset.
    let record = journal
        .get(&id)
        .await
        .expect("the journal answers")
        .expect("the lost-ACK session is in the authority");
    assert!(!record.closed, "the lost ACK closed the authority early");

    // The client retries by its Location, on another replica. The
    // registry asks the authority first: the session exists, the handle
    // names a staging the first close consumed, and the resume is
    // refused with a NAMED unavailable.
    let error = match replica_b
        .find_or_resume("acme", "releases", &id, store.as_ref(), &the_gate())
        .await
    {
        Ok(_) => panic!("the consumed staging cannot be resumed"),
        Err(error) => error,
    };
    assert_eq!(
        error.the_code(),
        "UNAVAILABLE",
        "the retry is a 503, never a 404: the session exists for the authority"
    );

    // The publication is there, exactly once, and it is the declared
    // content: the retry did not guess from the blob's existence, and it
    // did not duplicate anything.
    assert!(
        store.exists(&digest).await.expect("the store answers"),
        "the first close's publication vanished"
    );
    store.verify(&digest).await.expect("the blob verifies");

    // The reconciliation: after the TTL, the sweep closes the authority.
    // The consumed staging publishes nothing.
    let ttl = Duration::from_millis(20);
    let sweeper = UploadRegistry::with_journal(ttl, 8, Arc::clone(&journal));
    tokio::time::sleep(Duration::from_millis(60)).await;
    let _reconciled = sweeper.sweep(store.as_ref()).await.expect("the sweep");
    let closed = journal
        .get(&id)
        .await
        .expect("the journal answers")
        .expect("the record is there");
    assert!(
        closed.closed,
        "the lost ACK's authority was never reconciled"
    );
    // And the reconciliation added no publication: the blob is still the
    // one, verified.
    store
        .verify(&digest)
        .await
        .expect("the blob still verifies");
}

/// AC3 — cancelling a session cleans ONLY its own resources.
#[tokio::test]
async fn a_cancellation_cleans_only_its_own_resources() {
    let root = tempfile::tempdir().expect("a scratch root");
    let store = Arc::new(FileBlobStore::new(root.path()).expect("the file store"));
    let journal: Arc<dyn SessionJournal> = Arc::new(MemoryJournal::new());
    let registry = UploadRegistry::with_journal(Duration::from_secs(3600), 8, Arc::clone(&journal));

    let cancelled_content = the_content(11);
    let survivor_content = the_content(23);
    let cancelled_digest = the_digest_of(&cancelled_content);
    let survivor_digest = the_digest_of(&survivor_content);

    // Two concurrent uploads, each with its own staging.
    let cancelled = registry
        .open(
            "acme",
            "releases",
            store.begin().await.expect("a writer"),
            an_unlimited_ticket("acme").await,
        )
        .await
        .expect("the session opens");
    let cancelled_id = cancelled.lock().await.the_id().to_string();
    let survivor = registry
        .open(
            "acme",
            "releases",
            store.begin().await.expect("a writer"),
            an_unlimited_ticket("acme").await,
        )
        .await
        .expect("the session opens");
    let survivor_id = survivor.lock().await.the_id().to_string();

    // Each writes its content and confesses it: both authorities open,
    // both stagings durable.
    write_and_advance(
        &registry,
        &store,
        "acme",
        "releases",
        &cancelled_id,
        0,
        &cancelled_content,
    )
    .await;
    write_and_advance(
        &registry,
        &store,
        "acme",
        "releases",
        &survivor_id,
        0,
        &survivor_content,
    )
    .await;

    // The cancelled session's staging handle, to watch it disappear.
    let cancelled_handle = journal
        .get(&cancelled_id)
        .await
        .expect("the journal answers")
        .expect("the record is there")
        .handle;
    assert!(!cancelled_handle.is_empty());

    // THE CANCELLATION, as `DELETE /v2/<name>/blobs/uploads/<id>` does:
    // revive if needed, abort the store's staging, close the authority.
    {
        let shared = registry
            .find_or_resume(
                "acme",
                "releases",
                &cancelled_id,
                store.as_ref(),
                &the_gate(),
            )
            .await
            .expect("the journal answers")
            .expect("the session is of this scope");
        let mut session = shared.lock().await;
        if let Some(writer) = session.the_writer() {
            let _ = writer.abort().await;
        }
    }
    registry
        .close(&cancelled_id)
        .await
        .expect("the authority closes");

    // Only the cancelled session's staging is gone.
    assert!(
        !std::path::Path::new(&cancelled_handle).exists(),
        "the cancellation left its staging behind"
    );
    let survivor_record = journal
        .get(&survivor_id)
        .await
        .expect("the journal answers")
        .expect("the record is there");
    assert!(
        !survivor_record.closed,
        "the cancellation closed another writer's authority"
    );
    assert!(
        std::path::Path::new(&survivor_record.handle).exists(),
        "the cancellation deleted another writer's staging"
    );

    // The survivor commits the bytes it already wrote: nothing of the
    // cancellation leaked into its session.
    {
        let shared = registry
            .find_or_resume(
                "acme",
                "releases",
                &survivor_id,
                store.as_ref(),
                &the_gate(),
            )
            .await
            .expect("the journal answers")
            .expect("the session is of this scope");
        let mut session = shared.lock().await;
        let (writer, _ticket) = session
            .the_writer_and_ticket()
            .expect("the session has a writer");
        let published = writer
            .commit(CommitExpectation {
                digest: survivor_digest.clone(),
                length: survivor_content.len() as u64,
            })
            .await
            .expect("the survivor commits");
        assert_eq!(published, survivor_digest);
    }
    registry
        .close(&survivor_id)
        .await
        .expect("the survivor's authority closes");

    // The cancelled content was never published.
    assert!(
        !store
            .exists(&cancelled_digest)
            .await
            .expect("the store answers"),
        "the cancelled upload leaked its bytes"
    );
    // And the collector's ladder is undisturbed: the survivor's fresh
    // blob is refused as fresh -- a cancellation reclaims nothing.
    let reclaimed = store
        .delete_if_older_than(&survivor_digest, Duration::from_secs(3600))
        .await
        .expect("the collector answers");
    assert_eq!(
        reclaimed,
        Reclaimed::Fresh,
        "a cancellation must not turn the collector against a fresh blob"
    );
    store
        .verify(&survivor_digest)
        .await
        .expect("the survivor's blob is intact");
}

/// The `PATCH`-plus-authority walk, minus the wire: append, leave the
/// durable bytes in the store, advance the authority with the CAS and
/// release the handle when nothing is owed below the offset.
async fn write_and_advance(
    registry: &UploadRegistry,
    store: &FileBlobStore,
    account: &str,
    repository: &str,
    id: &str,
    version: u64,
    piece: &[u8],
) -> u64 {
    let session = registry
        .find_or_resume(account, repository, id, store, &the_gate())
        .await
        .expect("the journal answers")
        .expect("the session is of this scope");
    let durable = {
        let mut session = session.lock().await;
        let (writer, _ticket) = session
            .the_writer_and_ticket()
            .expect("the session has a writer");
        if !piece.is_empty() {
            writer.append(piece).await.expect("the piece is written");
        }
        session
            .flush_durable()
            .await
            .expect("the bytes are durable")
    };
    match registry.advance(id, version, durable).await {
        Advance::Admitted(next) => {
            let mut session = session.lock().await;
            session.set_journal_version(next);
            session.release_writer_when_possible();
            next
        }
        other => panic!("the authority refused the piece: {other:?}"),
    }
}
