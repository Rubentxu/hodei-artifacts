//! The location journal and the identity of the configured destination.
//!
//! Deterministic and offline: three small in-process file stores (the origin
//! the deployment serves and two candidate destinations, A and B), a location
//! journal and a content ledger in memory. No containers, no real S3, no
//! Dgraph. The falsable question: can changing the configured destination
//! (endpoint/bucket) make the journal reinterpret locations already written --
//! turning a placed blob invisible or authorizing a retirement under a
//! destination that never wrote the rows -- without anything refusing it?
//!
//! The answer: every boot with a declared destination passes a gate that
//! proves the placed rows of the journal belong to the destination it is
//! about to serve. Rows written for another destination (or written before
//! any identity was recorded) refuse the boot and stay exactly as they were:
//! no read is reinterpreted, no phase is advanced, nothing is retired.
//!
//! RED (NO DELIVERY NOTE): on the base commit the two A/B witnesses fail. The
//! journal represents the phase per digest alone, with no identity of the
//! destination the rows were written for, so the very same journal is read as
//! if B were the destination A placed the blobs on: a retired blob reads as
//! invisible, and a retirement the rows never belonged to is authorized.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hodei_artifacts_api::config::{MigrationDestination, S3ContentConfig};
use hodei_artifacts_api::recovery::{
    LocatedStore, PlacementRefusal, RelocateOperation, Relocated, Relocator, the_placement_gate,
};
use hodei_catalog::{
    CatalogError, ContentHold, ContentLedger, HoldScope, LocationEntry, LocationJournal,
    LocationLease, Phase,
};
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{BlobStore, FileBlobStore};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Fixtures: three small stores, a journal and a ledger in memory.
// ---------------------------------------------------------------------------

/// Deterministic content nobody seeds by hand.
fn the_content() -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut state: u64 = 0x243F_6A88_85A3_08D3;
    for _ in 0..97 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes
}

/// A store over its own temporary directory.
struct DirStore {
    inner: Arc<FileBlobStore>,
    _dir: TempDir,
}

impl DirStore {
    fn empty() -> Self {
        let dir = TempDir::new().expect("the store directory exists");
        Self {
            inner: Arc::new(FileBlobStore::new(dir.path()).expect("the store opens")),
            _dir: dir,
        }
    }

    fn the_store(&self) -> Arc<dyn BlobStore> {
        self.inner.clone() as Arc<dyn BlobStore>
    }

    /// The path of the blob inside the store: what a test that checks whether
    /// the origin copy is still in place needs.
    fn the_file_of(&self, digest: &ContentDigest) -> std::path::PathBuf {
        self.inner.the_path_of(digest)
    }
}

/// One row of the journal in memory: the phase, the fence, the live claim.
struct MemoryRow {
    phase: Phase,
    fence: u64,
    owner: Option<String>,
    token: Option<String>,
    lease_until: DateTime<Utc>,
}

/// The location journal in memory, with the lease and fence semantics the
/// relocation relies on, and the destination binding the gate decides on: a
/// take-over mints a NEW fence and token, the same owner renews its claim,
/// another owner on a live lease is a conflict, and the binding moves only
/// under the expected value it was read with.
struct MemoryJournal {
    rows: Mutex<HashMap<String, MemoryRow>>,
    owners: Mutex<HashMap<String, Vec<(String, String)>>>,
    destination: Mutex<Option<String>>,
    tokens: Mutex<u64>,
}

impl MemoryJournal {
    fn with_owners(digest: &ContentDigest, owners: &[(&str, &str)]) -> Arc<Self> {
        let key = digest.to_string();
        Arc::new(Self {
            rows: Mutex::new(HashMap::new()),
            owners: Mutex::new(
                [(
                    key,
                    owners
                        .iter()
                        .map(|(a, r)| (a.to_string(), r.to_string()))
                        .collect(),
                )]
                .into_iter()
                .collect(),
            ),
            destination: Mutex::new(None),
            tokens: Mutex::new(1),
        })
    }

    /// The phase the digest's row says now.
    fn the_phase(&self, digest: &ContentDigest) -> Option<Phase> {
        self.rows
            .lock()
            .ok()
            .and_then(|rows| rows.get(&digest.to_string()).map(|row| row.phase))
    }

    /// The destination the journal is bound to now.
    fn the_binding(&self) -> Option<String> {
        self.destination.lock().ok().and_then(|bound| bound.clone())
    }

    /// Plants a placed row WITHOUT a binding, exactly the state a journal
    /// carries when its rows were written by a boot that recorded no
    /// destination at all.
    fn seeds_legacy_row(&self, digest: &ContentDigest, phase: Phase) {
        let mut rows = self.rows.lock().expect("the rows are alive");
        rows.insert(
            digest.to_string(),
            MemoryRow {
                phase,
                fence: 1,
                owner: None,
                token: Some("legacy".to_string()),
                lease_until: Utc::now() - chrono::Duration::hours(1),
            },
        );
    }
}

#[async_trait]
impl LocationJournal for MemoryJournal {
    async fn location_of(
        &self,
        digest: &ContentDigest,
    ) -> Result<Option<LocationEntry>, CatalogError> {
        let rows = self
            .rows
            .lock()
            .map_err(|_| CatalogError::unavailable("the journal row is poisoned"))?;
        Ok(rows.get(&digest.to_string()).map(|row| LocationEntry {
            digest: digest.clone(),
            phase: row.phase,
            fence: row.fence,
            lease_until: row.lease_until,
        }))
    }

    async fn acquire_location(
        &self,
        digest: &ContentDigest,
        owner: &str,
        lease_for: Duration,
        now: DateTime<Utc>,
    ) -> Result<LocationLease, CatalogError> {
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| CatalogError::unavailable("the journal row is poisoned"))?;
        let row = rows.entry(digest.to_string()).or_insert(MemoryRow {
            phase: Phase::Origin,
            fence: 0,
            owner: None,
            token: None,
            lease_until: now - chrono::Duration::hours(1),
        });
        let lease_until = now + chrono::Duration::from_std(lease_for).unwrap();
        if row.lease_until > now {
            match row.owner.as_deref() {
                Some(live) if live == owner => {
                    row.lease_until = lease_until;
                    return Ok(LocationLease {
                        digest: digest.clone(),
                        fence: row.fence,
                        token: row.token.clone().unwrap_or_default(),
                        lease_until,
                    });
                }
                Some(_) => {
                    return Err(CatalogError::Conflict {
                        kind: "location",
                        key: digest.to_string(),
                        detail: "another writer holds the lease".to_string(),
                    });
                }
                None => {}
            }
        }
        row.fence += 1;
        let token = {
            let mut tokens = self
                .tokens
                .lock()
                .map_err(|_| CatalogError::unavailable("the journal tokens are poisoned"))?;
            let token = format!("token-{tokens}");
            *tokens += 1;
            token
        };
        row.owner = Some(owner.to_string());
        row.token = Some(token.clone());
        row.lease_until = lease_until;
        Ok(LocationLease {
            digest: digest.clone(),
            fence: row.fence,
            token,
            lease_until,
        })
    }

    async fn advance_location(
        &self,
        lease: &LocationLease,
        from: Phase,
        to: Phase,
    ) -> Result<LocationEntry, CatalogError> {
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| CatalogError::unavailable("the journal row is poisoned"))?;
        let row = rows.get_mut(&lease.digest.to_string()).ok_or_else(|| {
            CatalogError::PreconditionFailed {
                kind: "location",
                key: lease.digest.to_string(),
                detail: "no row".to_string(),
            }
        })?;
        let live = row.token.as_deref() == Some(lease.token.as_str())
            && row.fence == lease.fence
            && row.lease_until > Utc::now();
        if !live || row.phase != from {
            return Err(CatalogError::PreconditionFailed {
                kind: "location",
                key: lease.digest.to_string(),
                detail: "the claim is not the live one, or the phase moved".to_string(),
            });
        }
        row.phase = to;
        Ok(LocationEntry {
            digest: lease.digest.clone(),
            phase: to,
            fence: row.fence,
            lease_until: row.lease_until,
        })
    }

    async fn release_location(&self, lease: &LocationLease) -> Result<(), CatalogError> {
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| CatalogError::unavailable("the journal row is poisoned"))?;
        if let Some(row) = rows.get_mut(&lease.digest.to_string())
            && row.token.as_deref() == Some(lease.token.as_str())
        {
            row.owner = None;
            row.token = None;
        }
        Ok(())
    }

    async fn digest_owners(
        &self,
        digest: &ContentDigest,
    ) -> Result<Vec<(String, String)>, CatalogError> {
        let owners = self
            .owners
            .lock()
            .map_err(|_| CatalogError::unavailable("the journal owners are poisoned"))?;
        Ok(owners.get(&digest.to_string()).cloned().unwrap_or_default())
    }

    async fn destination_of(&self) -> Result<Option<String>, CatalogError> {
        Ok(self.the_binding())
    }

    async fn bind_destination(
        &self,
        expected: Option<&str>,
        identity: &str,
    ) -> Result<(), CatalogError> {
        let mut bound = self
            .destination
            .lock()
            .map_err(|_| CatalogError::unavailable("the journal binding is poisoned"))?;
        if bound.as_deref() != expected {
            return Err(CatalogError::Conflict {
                kind: "location binding",
                key: "destination".to_string(),
                detail: format!("the binding moved: it reads {bound:?}, not {expected:?}"),
            });
        }
        *bound = Some(identity.to_string());
        Ok(())
    }

    async fn has_live_placements(&self) -> Result<bool, CatalogError> {
        let rows = self
            .rows
            .lock()
            .map_err(|_| CatalogError::unavailable("the journal row is poisoned"))?;
        Ok(rows
            .values()
            .any(|row| matches!(row.phase, Phase::Switched | Phase::Retired)))
    }
}

/// A journal that never learned to record a destination: every read and write
/// of the binding answers that it cannot. The gate must not guess over it.
struct BlindJournal;

#[async_trait]
impl LocationJournal for BlindJournal {
    async fn location_of(
        &self,
        _digest: &ContentDigest,
    ) -> Result<Option<LocationEntry>, CatalogError> {
        Ok(None)
    }

    async fn acquire_location(
        &self,
        _digest: &ContentDigest,
        _owner: &str,
        _lease_for: Duration,
        _now: DateTime<Utc>,
    ) -> Result<LocationLease, CatalogError> {
        Err(CatalogError::unavailable(
            "the blind journal holds no lease",
        ))
    }

    async fn advance_location(
        &self,
        _lease: &LocationLease,
        _from: Phase,
        _to: Phase,
    ) -> Result<LocationEntry, CatalogError> {
        Err(CatalogError::unavailable("the blind journal moves no row"))
    }

    async fn release_location(&self, _lease: &LocationLease) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable(
            "the blind journal releases nothing",
        ))
    }

    async fn digest_owners(
        &self,
        _digest: &ContentDigest,
    ) -> Result<Vec<(String, String)>, CatalogError> {
        Err(CatalogError::unavailable(
            "the blind journal names no owner",
        ))
    }
}

/// The content ledger in memory: only what the relocation reads (the holds).
struct MemoryLedger {
    holds: Mutex<Vec<ContentHold>>,
}

impl MemoryLedger {
    fn holding(holds: Vec<ContentHold>) -> Arc<Self> {
        Arc::new(Self {
            holds: Mutex::new(holds),
        })
    }

    fn without_holds() -> Arc<Self> {
        Self::holding(Vec::new())
    }
}

#[async_trait]
impl ContentLedger for MemoryLedger {
    async fn content_roots(&self) -> Result<Vec<hodei_catalog::ContentRoot>, CatalogError> {
        Ok(Vec::new())
    }

    async fn holds(&self) -> Result<Vec<ContentHold>, CatalogError> {
        let holds = self
            .holds
            .lock()
            .map_err(|_| CatalogError::unavailable("the holds are poisoned"))?;
        Ok(holds.clone())
    }

    async fn place_hold(&self, hold: &ContentHold) -> Result<(), CatalogError> {
        if let Ok(mut holds) = self.holds.lock() {
            holds.push(hold.clone());
        }
        Ok(())
    }

    async fn release_hold(&self, id: &str) -> Result<bool, CatalogError> {
        if let Ok(mut holds) = self.holds.lock() {
            holds.retain(|hold| hold.id != id);
        }
        Ok(true)
    }

    async fn pending_run(&self) -> Result<Option<hodei_catalog::GcRun>, CatalogError> {
        Ok(None)
    }

    async fn last_swept_run(&self) -> Result<Option<hodei_catalog::GcRun>, CatalogError> {
        Ok(None)
    }

    async fn open_run(&self, _run: &hodei_catalog::GcRun) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable("this test opens no run"))
    }

    async fn complete_run(
        &self,
        _run_id: &str,
        _deleted: u64,
        _bytes_freed: u64,
        _at: DateTime<Utc>,
    ) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable("this test closes no run"))
    }

    async fn record_deletion(
        &self,
        _deletion: &hodei_catalog::GcDeletion,
    ) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable(
            "this test records no deletion: nothing here deletes",
        ))
    }

    async fn deletion_of(
        &self,
        _digest: &ContentDigest,
    ) -> Result<Option<hodei_catalog::GcDeletion>, CatalogError> {
        Ok(None)
    }
}

/// A digest hold, in force.
fn a_digest_hold(digest: &ContentDigest) -> ContentHold {
    ContentHold {
        id: "hold-digest".to_string(),
        scope: HoldScope::Digest {
            digest: digest.clone(),
        },
        reason: "legal".to_string(),
        actor: "operator".to_string(),
        created_at: Utc::now() - chrono::Duration::hours(1),
        expires_at: None,
    }
}

/// The destination a configuration names, reduced to its stable identity: the
/// tests speak of places exactly as the deployment's configuration does.
fn the_identity(bucket: &str, endpoint: &str) -> String {
    MigrationDestination::S3(S3ContentConfig {
        bucket: bucket.to_string(),
        endpoint: Some(endpoint.to_string()),
        region: None,
        tls: true,
        profile: None,
        part_size: None,
        max_inflight_parts: None,
        small_object_threshold: None,
        backend_version: None,
    })
    .the_stable_identity()
}

/// The deployment of the scenario: an origin holding the blob and the
/// destination its configuration names. The journal and the ledger are the
/// DURABLE pieces: exactly what a restart keeps while the configuration
/// changes around them.
struct Deployment {
    origin: DirStore,
    journal: Arc<MemoryJournal>,
    ledger: Arc<MemoryLedger>,
    bytes: Vec<u8>,
    digest: ContentDigest,
}

impl Deployment {
    async fn started() -> Self {
        let bytes = the_content();
        let digest = ContentDigest::of_bytes(&bytes);
        let origin = DirStore::empty();
        // A blob is born in the origin: the deployment serves it before any
        // migration exists.
        origin
            .the_store()
            .put(&bytes)
            .await
            .expect("the origin holds the born blob");
        let journal = MemoryJournal::with_owners(&digest, &[("acct", "repo")]);
        Self {
            origin,
            journal,
            ledger: MemoryLedger::without_holds(),
            bytes,
            digest,
        }
    }

    fn relocator(&self, destination: &DirStore) -> Relocator {
        Relocator::new(
            self.origin.the_store(),
            destination.the_store(),
            self.journal.clone() as Arc<dyn LocationJournal>,
            self.ledger.clone() as Arc<dyn ContentLedger>,
            1 << 20,
        )
    }

    fn serving(&self, destination: &DirStore) -> LocatedStore {
        LocatedStore::new(
            self.origin.the_store(),
            destination.the_store(),
            self.journal.clone() as Arc<dyn LocationJournal>,
        )
    }

    /// One relocation over one destination, run to completion.
    async fn runs(&self, destination: &DirStore, operation: RelocateOperation) -> Relocated {
        let relocator = self.relocator(destination);
        let place = relocator.reserve("acct").expect("the place is free");
        let report = relocator
            .relocate(&place, operation, std::slice::from_ref(&self.digest))
            .await
            .expect("the relocation runs");
        report.entries[0].result.clone()
    }

    /// A hold in force over the digest, placed for the next operation.
    async fn holds_the_digest(&self) {
        self.ledger
            .place_hold(&a_digest_hold(&self.digest))
            .await
            .expect("the hold is placed");
    }

    async fn drops_the_hold(&self) {
        self.ledger
            .release_hold("hold-digest")
            .await
            .expect("the hold is released");
    }
}

/// The gate a boot passes before serving with a declared destination.
async fn boot_with(journal: &Arc<MemoryJournal>, identity: &str) -> Result<(), PlacementRefusal> {
    the_placement_gate(journal.as_ref(), identity).await
}

// ---------------------------------------------------------------------------
// The A/B the falsable question asks: write locations under A, declare B.
// ---------------------------------------------------------------------------

/// The reads of a placed blob keep answering after the declared destination
/// changes, because the boot that names another place is refused before it
/// serves: changing the configuration never turns an already placed blob
/// invisible, and nothing of what was written under one destination is ever
/// reinterpreted as if another held it.
#[tokio::test]
async fn hsp425_changing_the_destination_never_turns_a_placed_blob_invisible() {
    let deployment = Deployment::started().await;
    let a = DirStore::empty();
    let identity_of_a = the_identity("bucket-a", "a.example");
    let identity_of_b = the_identity("bucket-b", "b.example");

    // Life under A: the boot proves the journal is A's, the blob is migrated,
    // its reads are switched to A and its origin copy is retired (moved
    // aside). A holds the only readable copy.
    boot_with(&deployment.journal, &identity_of_a)
        .await
        .expect("the first boot binds the journal to the destination it declares");
    assert_eq!(
        deployment.journal.the_binding().as_deref(),
        Some(identity_of_a.as_str())
    );
    a.the_store()
        .put(&deployment.bytes)
        .await
        .expect("A holds the copy");
    assert_eq!(
        deployment.runs(&a, RelocateOperation::Switch).await,
        Relocated::Switched
    );
    assert!(
        matches!(
            deployment.runs(&a, RelocateOperation::Retire).await,
            Relocated::Retired { .. }
        ),
        "the retirement runs under the destination that wrote the rows"
    );
    let served = deployment
        .serving(&a)
        .get(&deployment.digest)
        .await
        .expect("the placed blob is served while its destination is declared");
    assert_eq!(served, deployment.bytes);

    // The operator repoints the deployment's destination to B: same origin,
    // same durable journal, a new boot whose configuration names B.
    //
    // The ANSWER: the boot is refused, naming both places, and NOTHING is
    // served or moved -- the placed blob keeps being served by the destination
    // that wrote its rows, exactly as before the configuration changed.
    let refusal = boot_with(&deployment.journal, &identity_of_b)
        .await
        .expect_err("a boot that names another destination is refused");
    assert!(
        matches!(&refusal, PlacementRefusal::Mismatched { bound, declared }
            if bound == &identity_of_a && declared == &identity_of_b),
        "the refusal names the destination the rows were written for and the one declared: {refusal}"
    );
    let served = deployment
        .serving(&a)
        .get(&deployment.digest)
        .await
        .expect("the placed blob is still served by the destination that wrote its rows");
    assert_eq!(
        served, deployment.bytes,
        "changing the configured destination never turns a placed blob invisible"
    );
    assert_eq!(
        deployment.journal.the_phase(&deployment.digest),
        Some(Phase::Retired),
        "the phase the rows carry was written by its destination and nothing moved it"
    );
}

/// A retirement may only be advanced by the destination the rows were written
/// for: a destination the journal never placed anything on cannot take the
/// rows over and retire the origin copy under them, because the boot that
/// would build that retirement is refused first.
#[tokio::test]
async fn hsp425_a_retirement_cannot_be_authorized_under_a_foreign_destination() {
    let deployment = Deployment::started().await;
    let a = DirStore::empty();
    let b = DirStore::empty();
    let identity_of_a = the_identity("bucket-a", "a.example");
    let identity_of_b = the_identity("bucket-b", "b.example");

    // Life under A: the reads are switched to A, the origin copy is intact.
    boot_with(&deployment.journal, &identity_of_a)
        .await
        .expect("the boot binds the journal to A");
    a.the_store()
        .put(&deployment.bytes)
        .await
        .expect("A holds the copy");
    b.the_store()
        .put(&deployment.bytes)
        .await
        .expect("B holds the copy");
    assert_eq!(
        deployment.runs(&a, RelocateOperation::Switch).await,
        Relocated::Switched
    );

    // The operator repoints the destination to B and asks for the retirement
    // there. The boot that would run it is refused: the rows belong to A, and
    // no phase is advanced under B -- with the origin copy exactly where it
    // was, whatever B holds.
    let refusal = boot_with(&deployment.journal, &identity_of_b)
        .await
        .expect_err("a boot that names another destination is refused");
    assert!(
        matches!(&refusal, PlacementRefusal::Mismatched { bound, .. } if bound == &identity_of_a),
        "the refusal names the destination that wrote the rows: {refusal}"
    );
    assert_eq!(
        deployment.journal.the_phase(&deployment.digest),
        Some(Phase::Switched),
        "no retirement was authorized under a destination that did not write the rows"
    );
    assert!(
        deployment.origin.the_file_of(&deployment.digest).exists(),
        "the origin copy is intact: nothing retired it under a foreign destination"
    );
}

/// The rows a journal carries from before any destination was recorded cannot
/// be proven to belong to any declared place: the boot refuses, names the
/// reason, and the origin stays exactly as it is.
#[tokio::test]
async fn hsp425_rows_without_a_recorded_destination_refuse_any_declaration() {
    let deployment = Deployment::started().await;
    let identity_of_a = the_identity("bucket-a", "a.example");
    deployment
        .journal
        .seeds_legacy_row(&deployment.digest, Phase::Switched);

    let refusal = boot_with(&deployment.journal, &identity_of_a)
        .await
        .expect_err("a boot with a declared destination cannot prove the legacy rows belong to it");
    assert!(
        matches!(refusal, PlacementRefusal::Unidentified),
        "the refusal says the rows predate any recorded destination: {refusal}"
    );
    assert!(deployment.journal.the_binding().is_none());
    assert_eq!(
        deployment.journal.the_phase(&deployment.digest),
        Some(Phase::Switched),
        "the legacy row was not reinterpreted nor moved: it stays as it was"
    );
    assert!(
        deployment.origin.the_file_of(&deployment.digest).exists(),
        "the origin stays exactly as it is"
    );
}

/// The destination the journal is bound to keeps serving; a journal with NO
/// placed row left may change destination, because there is nothing left to
/// reinterpret; and the same place spelled differently is the same identity.
#[tokio::test]
async fn hsp425_the_bound_destination_serves_and_an_empty_journal_may_move() {
    let deployment = Deployment::started().await;
    let a = DirStore::empty();
    let identity_of_a = the_identity("bucket-a", "a.example");
    let identity_of_a_again = the_identity("bucket-a", "HTTPS://A.EXAMPLE/");
    let identity_of_b = the_identity("bucket-b", "b.example");
    assert_eq!(
        identity_of_a, identity_of_a_again,
        "the same place spelled differently answers the same identity"
    );

    boot_with(&deployment.journal, &identity_of_a)
        .await
        .expect("the first boot binds the journal");
    a.the_store()
        .put(&deployment.bytes)
        .await
        .expect("A holds the copy");
    deployment.runs(&a, RelocateOperation::Switch).await;
    // The same destination declared again serves: the rows are its.
    boot_with(&deployment.journal, &identity_of_a)
        .await
        .expect("the journal bound to the declared destination serves");
    // A different spelling of the same place is the same identity: it serves
    // too, and the binding did not move.
    boot_with(&deployment.journal, &identity_of_a_again)
        .await
        .expect("the same place under another spelling is the same identity");
    assert_eq!(
        deployment.journal.the_binding().as_deref(),
        Some(identity_of_a.as_str())
    );

    // The reads go back to the origin (a rollback): no row reads from a
    // destination any more, so the journal is free to follow another place.
    let rollback = deployment.runs(&a, RelocateOperation::Rollback).await;
    assert_eq!(rollback, Relocated::RolledBack);
    assert_eq!(
        deployment.journal.the_phase(&deployment.digest),
        Some(Phase::Origin),
        "the rollback left the row at the origin"
    );
    boot_with(&deployment.journal, &identity_of_b)
        .await
        .expect("an empty journal may follow another destination: nothing is left to reinterpret");
    assert_eq!(
        deployment.journal.the_binding().as_deref(),
        Some(identity_of_b.as_str())
    );
    assert!(
        deployment.origin.the_file_of(&deployment.digest).exists(),
        "the move of an empty journal touched no copy of the origin"
    );
}

/// Switch, retire and rollback keep their contract over a journal that
/// records the destination: holds stop a retirement with the origin intact,
/// the retirement moves the copy aside only under the destination that wrote
/// the rows, and the rollback puts verified bytes back.
#[tokio::test]
async fn hsp425_switch_retire_and_rollback_keep_their_contract_with_the_binding() {
    let deployment = Deployment::started().await;
    let a = DirStore::empty();
    let identity_of_a = the_identity("bucket-a", "a.example");

    boot_with(&deployment.journal, &identity_of_a)
        .await
        .expect("the boot binds the journal to the destination it declares");
    a.the_store()
        .put(&deployment.bytes)
        .await
        .expect("A holds the copy");
    assert_eq!(
        deployment.runs(&a, RelocateOperation::Switch).await,
        Relocated::Switched
    );

    // A hold in force stops the retirement with the origin intact.
    deployment.holds_the_digest().await;
    assert_eq!(
        deployment.runs(&a, RelocateOperation::Retire).await,
        Relocated::Held { hold: None },
        "a digest hold of no account leaks no identifier"
    );
    assert_eq!(
        deployment.journal.the_phase(&deployment.digest),
        Some(Phase::Switched)
    );
    assert!(
        deployment.origin.the_file_of(&deployment.digest).exists(),
        "the origin copy is intact under the hold"
    );

    // The hold is lifted: the retirement moves the origin copy aside, still
    // under the destination the rows were written for.
    deployment.drops_the_hold().await;
    assert!(
        matches!(
            deployment.runs(&a, RelocateOperation::Retire).await,
            Relocated::Retired { .. }
        ),
        "the retirement runs under its own destination"
    );
    assert_eq!(
        deployment.journal.the_phase(&deployment.digest),
        Some(Phase::Retired)
    );
    let served = deployment.serving(&a).get(&deployment.digest).await;
    assert_eq!(served.as_deref(), Ok(deployment.bytes.as_slice()));

    // The rollback puts verified bytes back in the origin and the reads go
    // there again.
    assert_eq!(
        deployment.runs(&a, RelocateOperation::Rollback).await,
        Relocated::RolledBack
    );
    assert_eq!(
        deployment.journal.the_phase(&deployment.digest),
        Some(Phase::Origin)
    );
    assert!(
        deployment.origin.the_file_of(&deployment.digest).exists(),
        "the origin copy was put back verified"
    );
    let served = deployment
        .serving(&a)
        .get(&deployment.digest)
        .await
        .expect("the origin serves after the rollback");
    assert_eq!(served, deployment.bytes);
}

/// A journal that cannot prove which destination its rows were written for
/// refuses a boot with a declared destination: the default answers of the
/// trait are errors, and the boot does not guess.
#[tokio::test]
async fn hsp425_a_journal_that_records_no_destination_refuses_the_declaration() {
    let identity_of_a = the_identity("bucket-a", "a.example");
    let refusal = the_placement_gate(&BlindJournal, &identity_of_a)
        .await
        .expect_err("the gate does not guess over a journal without the record");
    assert!(
        matches!(&refusal, PlacementRefusal::Unprovable { .. }),
        "the refusal says the journal cannot prove the destination of its rows: {refusal}"
    );
}
