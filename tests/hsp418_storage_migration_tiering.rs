//! HSP-418 (LST-15): verifiable migration that consumes a SECOND destination
//! configured by reference, and the tiering advisor made applicable under an
//! explicit decision.
//!
//! Deterministic and offline: two small in-process file stores (the origin the
//! deployment serves and the second destination the deployment named), a
//! location journal and a content ledger in memory. No containers, no real S3,
//! no gigabytes. The witnesses:
//!
//! - the configuration must be able to EXPRESS a second destination by
//!   reference (a directory or an S3-compatible store named in the config, not
//!   derived from a request);
//! - the relocation must never collect an object in the process: its
//!   verification and its restore travel through the bounded transfer of
//!   HSP-413 (one continuous read session, incremental hash), which a counter
//!   of whole-object `get` calls makes observable.
//!
//! RED (NO DELIVERY NOTE): on the base commit both witnesses fail. The
//! configuration silently drops a destination declared by reference (serde
//! ignores the unknown key, so the deployment cannot express one), and the
//! relocation materializes the object with one whole `get` per verification.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hodei_artifacts_api::config::ContentConfig;
use hodei_artifacts_api::recovery::{Migrator, Moved, RelocateOperation, Relocated, Relocator};
use hodei_artifacts_api::tiering::{
    Facts, PlacementDecision, PlacementError, TierConfig, TieringAdvisor, TieringConfig,
    TieringExecutor,
};
use hodei_catalog::{
    CatalogError, ContentHold, ContentLedger, HoldScope, LocationEntry, LocationJournal,
    LocationLease, Phase,
};
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{
    BlobError, BlobReadSession, BlobStore, BlobWriteSession, FileBlobStore, ReadPolicy,
    ReadRequest, ReadSessionInfo,
};
use hodei_hub::reclaim::{BlobReclaim, ConditionalBlob};
use serde_json::json;
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Fixtures: two small stores that count, a journal and a ledger in memory.
// ---------------------------------------------------------------------------

/// Deterministic content nobody seeds by hand: the digest is not the digest of
/// an obvious seed.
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

/// A store that COUNTS what the maintenance asks of it: the whole-object `get`
/// calls (the materializations), the store's own verified reads (`get_with`,
/// the route `verify` takes), and the read sessions opened (the streaming
/// route). Everything else is the wrapped store's own business.
struct CountingStore {
    inner: FileBlobStore,
    gets: AtomicU64,
    verified_reads: AtomicU64,
    opens: AtomicU64,
}

impl CountingStore {
    fn over(inner: FileBlobStore) -> Arc<Self> {
        Arc::new(Self {
            inner,
            gets: AtomicU64::new(0),
            verified_reads: AtomicU64::new(0),
            opens: AtomicU64::new(0),
        })
    }

    fn the_gets(&self) -> u64 {
        self.gets.load(Ordering::SeqCst)
    }

    fn the_verified_reads(&self) -> u64 {
        self.verified_reads.load(Ordering::SeqCst)
    }

    fn the_opens(&self) -> u64 {
        self.opens.load(Ordering::SeqCst)
    }

    /// The path of the blob inside the wrapped store: what the tests that
    /// damage a copy in place, or lose one, need.
    fn inner_file_of(&self, digest: &ContentDigest) -> std::path::PathBuf {
        self.inner.the_path_of(digest)
    }
}

/// A destination that cannot stage anything: every write session it would
/// open is refused. The failure of a destination half way, made deterministic.
#[derive(Default)]
struct RefusingDestination;

#[async_trait]
impl BlobStore for RefusingDestination {
    async fn put(&self, _bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        Err(BlobError::Unavailable("the destination refuses".to_owned()))
    }

    async fn get(&self, _digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        Err(BlobError::NotFound)
    }

    async fn exists(&self, _digest: &ContentDigest) -> Result<bool, BlobError> {
        Ok(false)
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        Err(BlobError::Unavailable("the destination refuses".to_owned()))
    }

    async fn begin_declared(
        &self,
        _expected: &ContentDigest,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        Err(BlobError::Unavailable("the destination refuses".to_owned()))
    }

    async fn get_with(
        &self,
        _digest: &ContentDigest,
        _policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        Err(BlobError::NotFound)
    }

    async fn length(&self, _digest: &ContentDigest) -> Result<u64, BlobError> {
        Err(BlobError::NotFound)
    }

    async fn read_range(
        &self,
        _digest: &ContentDigest,
        _offset: u64,
        _length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        Err(BlobError::NotFound)
    }

    async fn verify(&self, _digest: &ContentDigest) -> Result<(), BlobError> {
        Err(BlobError::NotFound)
    }
}

/// The ledger of the hold race of a retirement (goldfish P3): the FIRST read
/// of the holds answers NONE and every LATER read answers the hold, counted
/// by reads. The retirement reads the holds once BEFORE quarantining the
/// origin and once AFTER; so the first guard passes, the origin copy is moved
/// aside, and the second guard finds the hold -- the race is reached offline
/// for real, and the post-quarantine restore is genuinely exercised (without
/// the second read, the retirement would answer `held` without ever running
/// the restore, and none of the asserts would discriminate).
struct HoldOnSecondReadLedger {
    reads: AtomicU64,
    hold: Mutex<Option<ContentHold>>,
}

impl HoldOnSecondReadLedger {
    fn holding(hold: ContentHold) -> Arc<Self> {
        Arc::new(Self {
            reads: AtomicU64::new(0),
            hold: Mutex::new(Some(hold)),
        })
    }

    fn the_holds(&self) -> Vec<ContentHold> {
        self.hold
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .into_iter()
            .collect()
    }
}

#[async_trait]
impl ContentLedger for HoldOnSecondReadLedger {
    async fn content_roots(&self) -> Result<Vec<hodei_catalog::ContentRoot>, CatalogError> {
        Ok(Vec::new())
    }

    async fn holds(&self) -> Result<Vec<ContentHold>, CatalogError> {
        let read = self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(if read == 0 {
            Vec::new()
        } else {
            self.the_holds()
        })
    }

    async fn place_hold(&self, hold: &ContentHold) -> Result<(), CatalogError> {
        if let Ok(mut slot) = self.hold.lock() {
            *slot = Some(hold.clone());
        }
        Ok(())
    }

    async fn release_hold(&self, _id: &str) -> Result<bool, CatalogError> {
        if let Ok(mut slot) = self.hold.lock() {
            *slot = None;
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
        Err(CatalogError::unavailable("the race test opens no run"))
    }

    async fn complete_run(
        &self,
        _run_id: &str,
        _deleted: u64,
        _bytes_freed: u64,
        _at: DateTime<Utc>,
    ) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable("the race test closes no run"))
    }

    async fn record_deletion(
        &self,
        _deletion: &hodei_catalog::GcDeletion,
    ) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable(
            "the race test records no deletion: nothing here deletes",
        ))
    }

    async fn deletion_of(
        &self,
        _digest: &ContentDigest,
    ) -> Result<Option<hodei_catalog::GcDeletion>, CatalogError> {
        Ok(None)
    }
}

#[async_trait]
impl BlobStore for CountingStore {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(digest).await
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        self.inner.exists(digest).await
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin().await
    }

    async fn begin_declared(
        &self,
        expected: &ContentDigest,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin_declared(expected).await
    }

    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        self.verified_reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get_with(digest, policy).await
    }

    async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
        self.inner.length(digest).await
    }

    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        self.inner.read_range(digest, offset, length).await
    }

    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        self.inner.open_read(digest, request).await
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.inner.verify(digest).await
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        self.inner.reclaimer()
    }

    fn conditional(&self) -> Option<&dyn ConditionalBlob> {
        self.inner.conditional()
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
/// relocation relies on: a take-over mints a NEW fence and token, the same
/// owner renews its claim, another owner on a live lease is a conflict.
struct MemoryJournal {
    rows: Mutex<HashMap<String, MemoryRow>>,
    owners: Mutex<HashMap<String, Vec<(String, String)>>>,
    tokens: AtomicU64,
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
            tokens: AtomicU64::new(1),
        })
    }

    /// The phase the digest's row says now.
    fn the_phase(&self, digest: &ContentDigest) -> Option<Phase> {
        self.rows
            .lock()
            .ok()
            .and_then(|rows| rows.get(&digest.to_string()).map(|row| row.phase))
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
                // The same owner renews: same fence, same token.
                Some(live) if live == owner => {
                    row.lease_until = lease_until;
                    return Ok(LocationLease {
                        digest: digest.clone(),
                        fence: row.fence,
                        token: row.token.clone().unwrap_or_default(),
                        lease_until,
                    });
                }
                // Another owner holds a live claim: the conflict the fence exists for.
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
        // A take-over or a first claim: a NEW fence and token.
        row.fence += 1;
        let token = format!("token-{}", self.tokens.fetch_add(1, Ordering::SeqCst));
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
}

/// The content ledger in memory: only what the retirement reads (the holds).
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
        let mut holds = self
            .holds
            .lock()
            .map_err(|_| CatalogError::unavailable("the holds are poisoned"))?;
        holds.retain(|placed| placed.id != hold.id);
        holds.push(hold.clone());
        Ok(())
    }

    async fn release_hold(&self, id: &str) -> Result<bool, CatalogError> {
        let mut holds = self
            .holds
            .lock()
            .map_err(|_| CatalogError::unavailable("the holds are poisoned"))?;
        let before = holds.len();
        holds.retain(|placed| placed.id != id);
        Ok(holds.len() != before)
    }

    async fn pending_run(&self) -> Result<Option<hodei_catalog::GcRun>, CatalogError> {
        Ok(None)
    }

    async fn last_swept_run(&self) -> Result<Option<hodei_catalog::GcRun>, CatalogError> {
        Ok(None)
    }

    async fn open_run(&self, _run: &hodei_catalog::GcRun) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable(
            "the retirement test opens no collection run",
        ))
    }

    async fn complete_run(
        &self,
        _run_id: &str,
        _deleted: u64,
        _bytes_freed: u64,
        _at: DateTime<Utc>,
    ) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable(
            "the retirement test closes no collection run",
        ))
    }

    async fn record_deletion(
        &self,
        _deletion: &hodei_catalog::GcDeletion,
    ) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable(
            "the retirement test records no deletion: nothing here deletes",
        ))
    }

    async fn deletion_of(
        &self,
        _digest: &ContentDigest,
    ) -> Result<Option<hodei_catalog::GcDeletion>, CatalogError> {
        Ok(None)
    }
}

/// A hold on the digest itself, in force.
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

/// The whole scenario on small stores: origin, second destination, journal and
/// ledger, and the blob already copied to the destination (what a migration
/// leaves behind).
struct Scenario {
    origin: Arc<CountingStore>,
    destination: Arc<CountingStore>,
    journal: Arc<MemoryJournal>,
    _origin_dir: TempDir,
    _destination_dir: TempDir,
}

impl Scenario {
    async fn start() -> (Self, ContentDigest) {
        let origin_dir = TempDir::new().expect("the origin directory exists");
        let destination_dir = TempDir::new().expect("the destination directory exists");
        let origin = CountingStore::over(
            FileBlobStore::new(origin_dir.path()).expect("the origin store opens"),
        );
        let destination = CountingStore::over(
            FileBlobStore::new(destination_dir.path()).expect("the destination store opens"),
        );
        let bytes = the_content();
        let digest = ContentDigest::of_bytes(&bytes);
        // The deployment's origin holds the blob; the second destination is empty.
        origin.put(&bytes).await.expect("the origin holds the blob");
        let journal = MemoryJournal::with_owners(&digest, &[("acct", "repo")]);
        (
            Self {
                origin,
                destination,
                journal,
                _origin_dir: origin_dir,
                _destination_dir: destination_dir,
            },
            digest,
        )
    }

    /// The deployment's migration, origin to the second destination.
    fn migrator(&self) -> Migrator {
        Migrator::new(
            self.origin.clone() as Arc<dyn BlobStore>,
            self.destination.clone() as Arc<dyn BlobStore>,
            1 << 20,
            1 << 21,
        )
    }

    /// The deployment's relocator over the same pair, with the journal.
    fn relocator(&self, ledger: Arc<dyn ContentLedger>) -> Relocator {
        Relocator::new(
            self.origin.clone() as Arc<dyn BlobStore>,
            self.destination.clone() as Arc<dyn BlobStore>,
            self.journal.clone() as Arc<dyn LocationJournal>,
            ledger,
            1 << 20,
        )
        .with_lease(Duration::from_secs(90))
    }

    /// Copies the blob to the destination and leaves the row at `origin`,
    /// exactly as a migration does.
    async fn migrated(&self, digest: &ContentDigest) -> Moved {
        let migrator = self.migrator();
        let place = migrator.reserve("acct").expect("the place is free");
        let report = migrator
            .migrate(&place, std::slice::from_ref(digest))
            .await
            .expect("the migration runs");
        report.entries[0].moved.clone()
    }
}

// ---------------------------------------------------------------------------
// RED 1: the configuration cannot express a second destination by reference.
// ---------------------------------------------------------------------------

/// The deployment names the second destination BY REFERENCE in its
/// configuration: a directory or an S3-compatible store. The configuration
/// must keep what was declared -- a key the parser silently drops is a
/// destination the deployment cannot express, and an operator who believes
/// the copy went to the store they named is an operator whose bytes went
/// somewhere else.
#[test]
fn the_config_expresses_a_second_destination_by_reference() {
    let text = json!({
        "cas_path": "./data/hodei.cas",
        "migration_destination": {
            "kind": "filesystem",
            "path": "./data/second-store"
        }
    });
    let config: ContentConfig = serde_json::from_value(text).expect("the declaration parses");
    let round = serde_json::to_value(&config).expect("the config serializes");
    assert!(
        round.get("migration_destination").is_some(),
        "the config silently dropped the second destination declared by \
         reference: the deployment cannot express one, so no migration can \
         ever consume it (dropped: {round})"
    );
    assert_eq!(
        round["migration_destination"]["kind"], "filesystem",
        "the destination keeps the kind it was declared with"
    );
    assert_eq!(
        round["migration_destination"]["path"], "./data/second-store",
        "the destination keeps the path it was declared with"
    );
}

/// The same, for a second destination that is another S3-compatible store:
/// the S3-to-S3 case the slice exists for.
#[test]
fn the_config_expresses_a_second_s3_destination_by_reference() {
    let text = json!({
        "backend": "s3",
        "s3": {"bucket": "origin-bucket", "endpoint": "http://origin:9000", "profile": "garage"},
        "migration_destination": {
            "kind": "s3",
            "bucket": "second-bucket",
            "endpoint": "http://second:9000",
            "profile": "rustfs"
        }
    });
    let config: ContentConfig = serde_json::from_value(text).expect("the declaration parses");
    let round = serde_json::to_value(&config).expect("the config serializes");
    let destination = round.get("migration_destination");
    assert!(
        destination.is_some(),
        "the config silently dropped the second S3 destination declared by \
         reference (dropped: {round})"
    );
    assert_eq!(
        destination.unwrap()["bucket"],
        "second-bucket",
        "the second destination is a DIFFERENT bucket, by reference"
    );
    assert_eq!(
        destination.unwrap()["profile"],
        "rustfs",
        "the second destination keeps the declared backend family"
    );
}

// ---------------------------------------------------------------------------
// RED 2: the relocation materializes the object.
// ---------------------------------------------------------------------------

/// The whole relocation story -- switch, rollback, retire -- must not collect
/// the object in the process: every read of content travels through ONE
/// continuous read session (the bounded transfer of HSP-413), hashed as it
/// passes. The counter of whole-object `get` calls is the witness: a
/// relocation that materializes shows at least one `get` per verification.
#[tokio::test]
async fn the_relocation_never_materializes_the_object() {
    let (scenario, digest) = Scenario::start().await;
    let moved = scenario.migrated(&digest).await;
    assert!(
        matches!(moved, Moved::Migrated { .. }),
        "the migration copied the blob to the second destination: {moved:?}"
    );

    // The migration itself is already bounded (HSP-413): the origin and the
    // destination show zero whole-object reads, the sessions prove the stream.
    assert_eq!(
        scenario.origin.the_gets(),
        0,
        "the migration never materializes the origin"
    );
    assert_eq!(
        scenario.destination.the_gets(),
        0,
        "the migration never materializes the destination"
    );

    let ledger = MemoryLedger::without_holds() as Arc<dyn ContentLedger>;
    let relocator = scenario.relocator(ledger);

    // Switch: the destination must be VERIFIED before the row moves.
    {
        let place = relocator.reserve("acct").expect("the place is free");
        let report = relocator
            .relocate(
                &place,
                RelocateOperation::Switch,
                std::slice::from_ref(&digest),
            )
            .await
            .expect("the switch runs");
        assert_eq!(
            report.entries[0].result,
            Relocated::Switched,
            "the destination verified, the row switched"
        );
        assert_eq!(
            scenario.journal.the_phase(&digest),
            Some(Phase::Switched),
            "the journal is the only switch"
        );
    }

    // Rollback: the reads go back to the origin, which verifies.
    {
        let place = relocator.reserve("acct").expect("the place is free");
        let report = relocator
            .relocate(
                &place,
                RelocateOperation::Rollback,
                std::slice::from_ref(&digest),
            )
            .await
            .expect("the rollback runs");
        assert_eq!(
            report.entries[0].result,
            Relocated::RolledBack,
            "the rollback puts the reads back"
        );
        assert_eq!(
            scenario.journal.the_phase(&digest),
            Some(Phase::Origin),
            "the row says origin again"
        );
    }

    // Retire: switched first, no hold in force, origin aside (never deleted).
    {
        let place = relocator.reserve("acct").expect("the place is free");
        let report = relocator
            .relocate(
                &place,
                RelocateOperation::Switch,
                std::slice::from_ref(&digest),
            )
            .await
            .expect("the second switch runs");
        assert_eq!(report.entries[0].result, Relocated::Switched);
    }
    {
        let place = relocator.reserve("acct").expect("the place is free");
        let report = relocator
            .relocate(
                &place,
                RelocateOperation::Retire,
                std::slice::from_ref(&digest),
            )
            .await
            .expect("the retire runs");
        assert_eq!(
            report.entries[0].result,
            Relocated::Retired {
                origin_already_absent: false
            },
            "the origin copy moved aside, reversible, never deleted"
        );
    }

    // THE WITNESS: not one whole-object read in the whole story.
    assert_eq!(
        scenario.origin.the_gets(),
        0,
        "the relocation materialized the ORIGIN: {} whole-object reads",
        scenario.origin.the_gets()
    );
    assert_eq!(
        scenario.destination.the_gets(),
        0,
        "the relocation materialized the DESTINATION: {} whole-object reads",
        scenario.destination.the_gets()
    );
    assert!(
        scenario.destination.the_opens() > 0,
        "the destination was verified through read sessions (the stream), not through a whole-object read"
    );
}

// ---------------------------------------------------------------------------
// GREEN: the ACs of HSP-418, on the same two small stores.
// ---------------------------------------------------------------------------

/// AC1 (HSP-418): a destination failure half way allows no switch. The copy
/// that never published is an absent destination for the journal, the row
/// stays at `origin`, and the origin is exactly as it was.
#[tokio::test]
async fn a_destination_failure_half_way_allows_no_switch() {
    let (scenario, digest) = Scenario::start().await;
    // A destination that cannot stage anything: the failure is half way by
    // construction (the read of the origin succeeds, the write cannot start).
    let migrator = Migrator::new(
        scenario.origin.clone() as Arc<dyn BlobStore>,
        Arc::new(RefusingDestination) as Arc<dyn BlobStore>,
        1 << 20,
        1 << 21,
    );
    let place = migrator.reserve("acct").expect("the place is free");
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");
    assert_eq!(
        report.entries[0].moved,
        Moved::DestinationFailed,
        "the destination that refuses is a failure, never a success"
    );
    assert!(
        report.source_retained,
        "the origin was never written nor deleted"
    );

    // The switch refuses: nothing verified in the destination, the row stays.
    let ledger = MemoryLedger::without_holds() as Arc<dyn ContentLedger>;
    let relocator = scenario.relocator(ledger);
    let place = relocator.reserve("acct").expect("the place is free");
    let report = relocator
        .relocate(
            &place,
            RelocateOperation::Switch,
            std::slice::from_ref(&digest),
        )
        .await
        .expect("the switch runs");
    assert_eq!(
        report.entries[0].result,
        Relocated::DestinationAbsent,
        "a destination without verified bytes is absent, and absent allows no switch"
    );
    assert_eq!(
        scenario.journal.the_phase(&digest),
        Some(Phase::Origin),
        "the row stayed at origin: absent allows no switch"
    );
}

/// AC1 (HSP-418): a destination whose bytes do not hash to the digest allows
/// no switch -- not even AFTER the reads were switched: a retirement re-verifies
/// the destination, and a destination that stopped verifying stops the
/// retirement with the origin intact. This is the falsable question of the
/// task -- "can the original copy be retired before the destination and the
/// holds are verified?" -- answered NO, by construction, with its test.
#[tokio::test]
async fn the_origin_is_never_retired_before_the_destination_verifies() {
    let (scenario, digest) = Scenario::start().await;
    let migrated = scenario.migrated(&digest).await;
    assert!(matches!(migrated, Moved::Migrated { .. }));
    let ledger = MemoryLedger::without_holds() as Arc<dyn ContentLedger>;
    let relocator = scenario.relocator(ledger);
    {
        let place = relocator.reserve("acct").expect("the place is free");
        let report = relocator
            .relocate(
                &place,
                RelocateOperation::Switch,
                std::slice::from_ref(&digest),
            )
            .await
            .expect("the switch runs");
        assert_eq!(report.entries[0].result, Relocated::Switched);
    }
    // The destination copy is DAMAGED after the switch: someone wrote over
    // the object the destination was serving.
    std::fs::write(
        scenario.destination.inner_file_of(&digest),
        b"corrupted bytes, another content entirely",
    )
    .expect("the destination copy is damaged in place");

    {
        let place = relocator.reserve("acct").expect("the place is free");
        let report = relocator
            .relocate(
                &place,
                RelocateOperation::Retire,
                std::slice::from_ref(&digest),
            )
            .await
            .expect("the retire runs");
        assert_eq!(
            report.entries[0].result,
            Relocated::DestinationCorrupt,
            "the retirement re-verifies the destination and refuses the damaged one"
        );
        assert_eq!(
            scenario.journal.the_phase(&digest),
            Some(Phase::Switched),
            "the row did not advance: the origin copy is still in place"
        );
        assert!(
            scenario.origin.inner_file_of(&digest).exists(),
            "THE ANSWER: the original copy is NOT retired while the destination does not verify"
        );
    }
}

/// AC2 (HSP-418): a hold in force reaches the digest, the retirement answers
/// `held` and the origin copy stays exactly where it was.
#[tokio::test]
async fn a_hold_in_force_stops_the_retirement_with_the_origin_intact() {
    let (scenario, digest) = Scenario::start().await;
    let migrated = scenario.migrated(&digest).await;
    assert!(matches!(migrated, Moved::Migrated { .. }));
    let ledger = MemoryLedger::holding(vec![a_digest_hold(&digest)]) as Arc<dyn ContentLedger>;
    let relocator = scenario.relocator(ledger);
    {
        let place = relocator.reserve("acct").expect("the place is free");
        let report = relocator
            .relocate(
                &place,
                RelocateOperation::Switch,
                std::slice::from_ref(&digest),
            )
            .await
            .expect("the switch runs");
        assert_eq!(report.entries[0].result, Relocated::Switched);
    }
    {
        let place = relocator.reserve("acct").expect("the place is free");
        let report = relocator
            .relocate(
                &place,
                RelocateOperation::Retire,
                std::slice::from_ref(&digest),
            )
            .await
            .expect("the retire runs");
        assert_eq!(
            report.entries[0].result,
            Relocated::Held { hold: None },
            "a digest hold of no account leaks no identifier"
        );
        assert_eq!(scenario.journal.the_phase(&digest), Some(Phase::Switched));
        assert!(
            scenario.origin.inner_file_of(&digest).exists(),
            "the origin copy is intact under the hold"
        );
    }
}

/// AC2 (HSP-418): a hold that appears WHILE the origin copy is being moved
/// aside puts the origin back -- pumped from the destination through the
/// bounded transfer -- and leaves the reads where they were. The ledger
/// answers the FIRST read of the holds empty and the SECOND with the hold:
/// exactly the two reads of one retirement, so the race is real, the
/// post-quarantine guard is required, and the restore below is genuinely
/// executed. The counter is its witness.
#[tokio::test]
async fn a_hold_appearing_mid_retirement_puts_the_origin_back_pumped() {
    let (scenario, digest) = Scenario::start().await;
    let migrated = scenario.migrated(&digest).await;
    assert!(matches!(migrated, Moved::Migrated { .. }));
    let ledger = HoldOnSecondReadLedger::holding(a_digest_hold(&digest));
    let relocator = scenario.relocator(ledger.clone() as Arc<dyn ContentLedger>);
    {
        let place = relocator.reserve("acct").expect("the place is free");
        let report = relocator
            .relocate(
                &place,
                RelocateOperation::Switch,
                std::slice::from_ref(&digest),
            )
            .await
            .expect("the switch runs");
        assert_eq!(report.entries[0].result, Relocated::Switched);
    }
    {
        let place = relocator.reserve("acct").expect("the place is free");
        let report = relocator
            .relocate(
                &place,
                RelocateOperation::Retire,
                std::slice::from_ref(&digest),
            )
            .await
            .expect("the retire runs");
        assert_eq!(
            report.entries[0].result,
            Relocated::Held { hold: None },
            "the hold that appeared is the answer"
        );
        assert_eq!(
            scenario.journal.the_phase(&digest),
            Some(Phase::Switched),
            "the reads stay at the destination"
        );
        assert!(
            scenario.origin.inner_file_of(&digest).exists(),
            "THE ORIGIN WAS PUT BACK: the pumped restore rebuilt the live copy"
        );
        let restored = std::fs::read(scenario.origin.inner_file_of(&digest)).unwrap();
        assert_eq!(
            ContentDigest::of_bytes(&restored),
            digest,
            "what came back is the blob, byte for byte"
        );
    }
    // The streaming witness: even the restore asked for no whole object.
    assert_eq!(
        scenario.origin.the_gets(),
        0,
        "the pumped restore never materialized the ORIGIN"
    );
    assert_eq!(
        scenario.destination.the_gets(),
        0,
        "the pumped restore never materialized the DESTINATION: {} gets",
        scenario.destination.the_gets()
    );
}

/// AC1/AC2 (HSP-418): a rollback with the ORIGIN LOST rebuilds the live copy
/// from the destination -- pumped, verified -- and the reads go back to an
/// origin that verifies.
#[tokio::test]
async fn a_rollback_rebuilds_a_lost_origin_from_the_destination_pumped() {
    let (scenario, digest) = Scenario::start().await;
    let migrated = scenario.migrated(&digest).await;
    assert!(matches!(migrated, Moved::Migrated { .. }));
    let ledger = MemoryLedger::without_holds() as Arc<dyn ContentLedger>;
    let relocator = scenario.relocator(ledger);
    {
        let place = relocator.reserve("acct").expect("the place is free");
        let report = relocator
            .relocate(
                &place,
                RelocateOperation::Switch,
                std::slice::from_ref(&digest),
            )
            .await
            .expect("the switch runs");
        assert_eq!(report.entries[0].result, Relocated::Switched);
    }
    // The origin copy is LOST (an operator's accident, not this code: this
    // code never deletes).
    std::fs::remove_file(scenario.origin.inner_file_of(&digest)).expect("the origin copy is gone");
    {
        let place = relocator.reserve("acct").expect("the place is free");
        let report = relocator
            .relocate(
                &place,
                RelocateOperation::Rollback,
                std::slice::from_ref(&digest),
            )
            .await
            .expect("the rollback runs");
        assert_eq!(
            report.entries[0].result,
            Relocated::RolledBack,
            "the rollback rebuilt the origin from the destination"
        );
        assert_eq!(scenario.journal.the_phase(&digest), Some(Phase::Origin));
        let restored = std::fs::read(scenario.origin.inner_file_of(&digest)).unwrap();
        assert_eq!(
            ContentDigest::of_bytes(&restored),
            digest,
            "the rebuilt copy is the blob, byte for byte"
        );
    }
    assert_eq!(
        scenario.origin.the_gets(),
        0,
        "the pumped rebuild never materialized the ORIGIN"
    );
    assert_eq!(
        scenario.destination.the_gets(),
        0,
        "the pumped rebuild never materialized the DESTINATION"
    );
}

// ---------------------------------------------------------------------------
// GREEN: the applicable advisor (HSP-418) -- placement under an EXPLICIT
// decision, over the very same pair of stores.
// ---------------------------------------------------------------------------

/// A third store that belongs to nobody: no operation of this scenario may
/// ever touch it (the destination a request did not choose is not a fallback).
#[tokio::test]
async fn no_operation_ever_touches_a_store_the_deployment_did_not_name() {
    let (scenario, digest) = Scenario::start().await;
    let third_dir = TempDir::new().expect("the third directory exists");
    let third =
        CountingStore::over(FileBlobStore::new(third_dir.path()).expect("the third store opens"));
    let migrated = scenario.migrated(&digest).await;
    assert!(matches!(migrated, Moved::Migrated { .. }));
    let ledger = MemoryLedger::without_holds() as Arc<dyn ContentLedger>;
    let relocator = scenario.relocator(ledger);
    for operation in [
        RelocateOperation::Switch,
        RelocateOperation::Rollback,
        RelocateOperation::Switch,
    ] {
        let place = relocator.reserve("acct").expect("the place is free");
        let _ = relocator
            .relocate(&place, operation, std::slice::from_ref(&digest))
            .await
            .expect("the operation runs");
    }
    assert_eq!(third.the_gets(), 0, "nobody read the third store");
    assert_eq!(third.the_opens(), 0, "nobody opened the third store");
    assert_eq!(
        third.the_verified_reads(),
        0,
        "nobody verified through the third store"
    );
}

/// The applicable advisor, end to end: an explicit decision places the blob
/// in an eligible tier -- copy, verify, switch -- the origin stays intact,
/// and the report carries the provenance of the decision and of the facts.
#[tokio::test]
async fn a_placement_under_an_explicit_decision_copies_verifies_and_switches() {
    let (scenario, digest) = Scenario::start().await;
    let ledger = MemoryLedger::without_holds() as Arc<dyn ContentLedger>;
    let executor = executor_with(&scenario, ledger, true).expect("the placement opt-in is set");
    let decision =
        PlacementDecision::explicit(digest.clone(), "warm", "operator/alice").expect("decided");
    // The facts the caller gathered: old enough, big enough, shared once.
    let facts = Facts {
        size_bytes: 1 << 20,
        age_secs: Some(200 * 86_400),
        references: 1,
    };
    let report = executor
        .place(&decision, facts, "acct")
        .await
        .expect("the placement runs");
    assert_eq!(report.tier, "warm");
    assert_eq!(report.digest, digest.to_string());
    assert_eq!(report.decided_by, "operator/alice");
    assert_eq!(
        report.recommended_tier, "cold",
        "the coldest eligible tier is cold"
    );
    assert!(
        !report.matches_recommendation,
        "the operator chose warm, not the coldest"
    );
    assert!(
        report.switched,
        "the reads go to the destination through the journal"
    );
    assert!(
        report.origin_retained,
        "the origin copy is intact: tiering never deletes"
    );
    assert!(
        report.reasons.iter().any(|c| c.fact == "age_secs"),
        "the report cites the facts the eligibility used"
    );
    assert_eq!(
        scenario.journal.the_phase(&digest),
        Some(Phase::Switched),
        "the journal is the only switch, and it switched"
    );
    assert!(
        scenario.origin.inner_file_of(&digest).exists(),
        "the origin copy was NOT retired: retirement is a separate, explicit call"
    );
    // The streaming witness for the whole placement.
    assert_eq!(
        scenario.origin.the_gets(),
        0,
        "the placement never materialized"
    );
    assert_eq!(
        scenario.destination.the_gets(),
        0,
        "the placement never materialized"
    );
}

/// The gates of the applicable advisor: no executor without the opt-in, no
/// placement without an explicit decision naming a declared tier the facts
/// satisfy.
#[tokio::test]
async fn the_placement_gates_refuse_what_the_policy_does_not_allow() {
    let (scenario, digest) = Scenario::start().await;
    let ledger = MemoryLedger::without_holds() as Arc<dyn ContentLedger>;
    // Without the opt-in there is NO executor at all: the construction itself
    // refuses, so nothing can be placed, not even by explicit decision.
    assert!(
        matches!(
            executor_with(&scenario, ledger.clone(), false),
            Err(PlacementError::Disabled)
        ),
        "an advisor without the opt-in has no applicable half"
    );
    let executor = executor_with(&scenario, ledger, true).expect("the placement opt-in is set");
    let facts = Facts {
        size_bytes: 1 << 20,
        age_secs: Some(200 * 86_400),
        references: 1,
    };
    // An unknown tier is refused.
    let unknown =
        PlacementDecision::explicit(digest.clone(), "archive", "operator/alice").expect("decided");
    assert_eq!(
        executor.place(&unknown, facts, "acct").await,
        Err(PlacementError::UnknownTier {
            tier: "archive".to_string()
        })
    );
    // A tier the facts do not satisfy is refused, citing the condition.
    let young =
        PlacementDecision::explicit(digest.clone(), "cold", "operator/alice").expect("decided");
    let young_facts = Facts {
        size_bytes: 1 << 20,
        age_secs: Some(86_400),
        references: 1,
    };
    let Err(PlacementError::NotEligible { tier, blocked }) =
        executor.place(&young, young_facts, "acct").await
    else {
        panic!("a young blob is not cold-eligible");
    };
    assert_eq!(tier, "cold");
    assert!(blocked.contains("min_age_secs"), "{blocked}");
    // A decision with nobody behind it is not a decision.
    assert!(PlacementDecision::explicit(digest, "warm", "   ").is_none());
}

/// The applicable advisor of the scenario: the ladder hot/warm/cold, the
/// deployment's own migration machinery, and the opt-in.
fn executor_with(
    scenario: &Scenario,
    ledger: Arc<dyn ContentLedger>,
    placement_enabled: bool,
) -> Result<TieringExecutor, PlacementError> {
    let day = 86_400u64;
    let ladder = vec![
        TierConfig {
            name: "hot".to_string(),
            monthly_cost_micro_per_gib: 23_000_000,
            min_age_secs: 0,
            min_size_bytes: 0,
            max_references: None,
        },
        TierConfig {
            name: "warm".to_string(),
            monthly_cost_micro_per_gib: 12_500_000,
            min_age_secs: 30 * day,
            min_size_bytes: 1024,
            max_references: None,
        },
        TierConfig {
            name: "cold".to_string(),
            monthly_cost_micro_per_gib: 4_000_000,
            min_age_secs: 180 * day,
            min_size_bytes: 1024,
            max_references: Some(1),
        },
    ];
    let config = TieringConfig {
        cost_unit: "USD".to_string(),
        tiers: ladder,
        max_digests: 200,
        max_rows: 10_000,
        max_response_bytes: 256 * 1024,
        timeout_secs: 20,
        max_concurrent: 4,
        placement_enabled,
        usage_guard: None,
    };
    let advisor = Arc::new(TieringAdvisor::new(config).expect("the ladder validates"));
    let migrator = Arc::new(scenario.migrator());
    let relocator = Arc::new(scenario.relocator(ledger));
    TieringExecutor::new(advisor, migrator, relocator)
}

// ---------------------------------------------------------------------------
// P2 witness (goldfish round): a pump that fails MID-transfer is the verdict,
// never a re-route. The restore's fallback belongs to the OPEN, and only to
// the open.
// ---------------------------------------------------------------------------

/// A destination whose read sessions die after the FIRST chunk once the flag
/// is set -- a mid-transfer source failure, made deterministic. It counts its
/// own whole-object reads and session opens.
struct MidFailStore {
    inner: FileBlobStore,
    broken: Arc<std::sync::atomic::AtomicBool>,
    gets: AtomicU64,
    opens: AtomicU64,
}

impl MidFailStore {
    fn over(inner: FileBlobStore, broken: Arc<std::sync::atomic::AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            broken,
            gets: AtomicU64::new(0),
            opens: AtomicU64::new(0),
        })
    }

    fn the_gets(&self) -> u64 {
        self.gets.load(Ordering::SeqCst)
    }

    fn the_opens(&self) -> u64 {
        self.opens.load(Ordering::SeqCst)
    }
}

/// The session that serves exactly one chunk and then dies with its source's
/// own error, once the transfer is marked broken.
struct MidFailSession {
    inner: Box<dyn BlobReadSession>,
    broken: Arc<std::sync::atomic::AtomicBool>,
    served_chunks: usize,
}

#[async_trait]
impl BlobReadSession for MidFailSession {
    fn the_info(&self) -> &ReadSessionInfo {
        self.inner.the_info()
    }

    async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>, BlobError> {
        if self.broken.load(Ordering::SeqCst) && self.served_chunks >= 1 {
            return Err(BlobError::Unavailable(
                "the transfer broke mid-stream".to_owned(),
            ));
        }
        let chunk = self.inner.next_chunk().await?;
        if chunk.is_some() {
            self.served_chunks += 1;
        }
        Ok(chunk)
    }

    fn bytes_read(&self) -> u64 {
        self.inner.bytes_read()
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        self.inner.close().await
    }
}

#[async_trait]
impl BlobStore for MidFailStore {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(digest).await
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        self.inner.exists(digest).await
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin().await
    }

    async fn begin_declared(
        &self,
        expected: &ContentDigest,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin_declared(expected).await
    }

    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        self.inner.get_with(digest, policy).await
    }

    async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
        self.inner.length(digest).await
    }

    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        self.inner.read_range(digest, offset, length).await
    }

    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(MidFailSession {
            inner: self.inner.open_read(digest, request).await?,
            broken: Arc::clone(&self.broken),
            served_chunks: 0,
        }))
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.inner.verify(digest).await
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        self.inner.reclaimer()
    }

    fn conditional(&self) -> Option<&dyn ConditionalBlob> {
        self.inner.conditional()
    }
}

/// The ledger of the mid-failure race: the FIRST read of the holds answers
/// none; the SECOND (after the origin copy was moved aside) answers the hold
/// AND breaks the destination's transfers, so the restore's pump dies
/// mid-stream. One flip, deterministic.
struct MidRaceLedger {
    reads: AtomicU64,
    hold: Mutex<Option<ContentHold>>,
    break_the_transfer: Arc<std::sync::atomic::AtomicBool>,
}

impl MidRaceLedger {
    fn arming(
        hold: ContentHold,
        break_the_transfer: Arc<std::sync::atomic::AtomicBool>,
    ) -> Arc<Self> {
        Arc::new(Self {
            reads: AtomicU64::new(0),
            hold: Mutex::new(Some(hold)),
            break_the_transfer,
        })
    }
}

#[async_trait]
impl ContentLedger for MidRaceLedger {
    async fn content_roots(&self) -> Result<Vec<hodei_catalog::ContentRoot>, CatalogError> {
        Ok(Vec::new())
    }

    async fn holds(&self) -> Result<Vec<ContentHold>, CatalogError> {
        let read = self.reads.fetch_add(1, Ordering::SeqCst);
        if read >= 1 {
            self.break_the_transfer.store(true, Ordering::SeqCst);
        }
        let hold = self.hold.lock().ok().and_then(|slot| slot.clone());
        Ok(if read >= 1 {
            hold.into_iter().collect()
        } else {
            Vec::new()
        })
    }

    async fn place_hold(&self, hold: &ContentHold) -> Result<(), CatalogError> {
        if let Ok(mut slot) = self.hold.lock() {
            *slot = Some(hold.clone());
        }
        Ok(())
    }

    async fn release_hold(&self, _id: &str) -> Result<bool, CatalogError> {
        Ok(true)
    }

    async fn pending_run(&self) -> Result<Option<hodei_catalog::GcRun>, CatalogError> {
        Ok(None)
    }

    async fn last_swept_run(&self) -> Result<Option<hodei_catalog::GcRun>, CatalogError> {
        Ok(None)
    }

    async fn open_run(&self, _run: &hodei_catalog::GcRun) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable("the mid-race test opens no run"))
    }

    async fn complete_run(
        &self,
        _run_id: &str,
        _deleted: u64,
        _bytes_freed: u64,
        _at: DateTime<Utc>,
    ) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable("the mid-race test closes no run"))
    }

    async fn record_deletion(
        &self,
        _deletion: &hodei_catalog::GcDeletion,
    ) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable(
            "the mid-race test records no deletion",
        ))
    }

    async fn deletion_of(
        &self,
        _digest: &ContentDigest,
    ) -> Result<Option<hodei_catalog::GcDeletion>, CatalogError> {
        Ok(None)
    }
}

/// THE DOCTRINE (HSP-413, goldfish P2): a hold appears mid-retirement and the
/// restore's pump dies MID-transfer -- the failure is the verdict. The origin
/// stays aside, the phase stays `switched`, the destination keeps serving, and
/// NOT ONE whole-object read answers the failure: the fallback belongs to the
/// open, and only to the open. The counter of `get` calls is the witness that
/// no re-route happened behind the pump's back.
#[tokio::test]
async fn a_mid_transfer_pump_failure_is_the_verdict_never_a_reroute() {
    let origin_dir = TempDir::new().expect("the origin directory exists");
    let destination_dir = TempDir::new().expect("the destination directory exists");
    let broken = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let origin =
        CountingStore::over(FileBlobStore::new(origin_dir.path()).expect("the origin store opens"));
    let destination = MidFailStore::over(
        FileBlobStore::new(destination_dir.path()).expect("the destination store opens"),
        Arc::clone(&broken),
    );
    let bytes = the_content();
    let digest = ContentDigest::of_bytes(&bytes);
    origin.put(&bytes).await.expect("the origin holds the blob");
    let journal = MemoryJournal::with_owners(&digest, &[("acct", "repo")]);

    let migrator = Migrator::new(
        origin.clone() as Arc<dyn BlobStore>,
        destination.clone() as Arc<dyn BlobStore>,
        1 << 20,
        1 << 21,
    );
    {
        let place = migrator.reserve("acct").expect("the place is free");
        let report = migrator
            .migrate(&place, std::slice::from_ref(&digest))
            .await
            .expect("the migration runs");
        assert!(
            matches!(report.entries[0].moved, Moved::Migrated { .. }),
            "the copy reached the destination while the transfers were healthy"
        );
    }
    let ledger = MidRaceLedger::arming(a_digest_hold(&digest), Arc::clone(&broken));
    let relocator = Relocator::new(
        origin.clone() as Arc<dyn BlobStore>,
        destination.clone() as Arc<dyn BlobStore>,
        journal.clone() as Arc<dyn LocationJournal>,
        ledger as Arc<dyn ContentLedger>,
        1 << 20,
    )
    .with_lease(Duration::from_secs(90));
    {
        let place = relocator.reserve("acct").expect("the place is free");
        let report = relocator
            .relocate(
                &place,
                RelocateOperation::Switch,
                std::slice::from_ref(&digest),
            )
            .await
            .expect("the switch runs");
        assert_eq!(
            report.entries[0].result,
            Relocated::Switched,
            "the switch ran while the transfers were healthy"
        );
    }
    {
        let place = relocator.reserve("acct").expect("the place is free");
        let report = relocator
            .relocate(
                &place,
                RelocateOperation::Retire,
                std::slice::from_ref(&digest),
            )
            .await
            .expect("the retire runs");
        assert_eq!(
            report.entries[0].result,
            Relocated::HeldOriginAside { hold: None },
            "the hold appeared, the restore's pump died mid-transfer, and the \
             verdict is HONEST: the origin copy stays aside"
        );
        assert_eq!(
            journal.the_phase(&digest),
            Some(Phase::Switched),
            "the reads stay at the destination"
        );
    }
    // THE WITNESS: the mid-transfer failure asked for NO whole-object read.
    // On the struck post-pump fallback this counter shows 1 (and the re-route
    // would even have succeeded, masking the failure as a clean `held`).
    assert_eq!(
        destination.the_gets(),
        0,
        "the failed pump re-routed to a materialized read: {} gets",
        destination.the_gets()
    );
    assert!(
        destination.the_opens() > 0,
        "the restore went through the bounded transfer's sessions"
    );
    assert!(
        !origin.inner_file_of(&digest).exists(),
        "the origin copy stays aside: a broken restore is reported, never faked"
    );
}
