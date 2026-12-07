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
use hodei_catalog::{
    CatalogError, ContentHold, ContentLedger, HoldScope, LocationEntry, LocationJournal,
    LocationLease, Phase,
};
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{
    BlobError, BlobReadSession, BlobStore, BlobWriteSession, FileBlobStore, ReadPolicy, ReadRequest,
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

    #[allow(dead_code)]
    fn the_verified_reads(&self) -> u64 {
        self.verified_reads.load(Ordering::SeqCst)
    }

    #[allow(dead_code)]
    fn the_opens(&self) -> u64 {
        self.opens.load(Ordering::SeqCst)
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
        if let Some(row) = rows.get_mut(&lease.digest.to_string()) {
            if row.token.as_deref() == Some(lease.token.as_str()) {
                row.owner = None;
                row.token = None;
            }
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
            .migrate(&place, &[digest.clone()])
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
            .relocate(&place, RelocateOperation::Switch, &[digest.clone()])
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
            .relocate(&place, RelocateOperation::Rollback, &[digest.clone()])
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
            .relocate(&place, RelocateOperation::Switch, &[digest.clone()])
            .await
            .expect("the second switch runs");
        assert_eq!(report.entries[0].result, Relocated::Switched);
    }
    {
        let place = relocator.reserve("acct").expect("the place is free");
        let report = relocator
            .relocate(&place, RelocateOperation::Retire, &[digest.clone()])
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
