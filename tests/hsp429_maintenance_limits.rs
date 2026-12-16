//! The maintenance with real limits and a shared transfer.
//!
//! The focal cases, all deterministic and without containers, over stores
//! that lie, hang or forbid what the maintenance must not ask for:
//!
//! - a source that declares its sessions and whose open breaks the way a
//!   network breaks can NOT degrade the transfer into a materialized read
//!   of the whole object: the failure is typed, the whole `get` never
//!   happens, and the origin stays intact;
//! - the ceiling of a blob is applied BEFORE verifying the destination and
//!   DURING every read: a destination above the cap is refused without a
//!   single verification, and a destination that lies about its length is
//!   stopped when the bytes pass the cap, not after;
//! - a session that breaks in the middle of a transfer is never rerouted:
//!   the verdict is the failure, and the origin, the holds and the
//!   references stay as they were.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hodei_artifacts_api::recovery::{
    LocatedStore, Migrator, Moved, RecoveryError, RelocateOperation, Relocated, Relocator,
    RepairError, RepairOutcome, Repairer, Scrubber, Was,
};
use hodei_catalog::{
    CatalogError, ContentHold, ContentLedger, LocationEntry, LocationJournal, LocationLease, Phase,
};
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{
    BlobError, BlobReadSession, BlobStore, BlobWriteSession, CommitExpectation, FileBlobStore,
    READ_CHUNK_BYTES, ReadPolicy, ReadRequest, ReadSessionInfo,
};
use hodei_hub::reclaim::{BlobReclaim, ConditionalBlob};
use hodei_hub::verified_read::{VerifiedReadError, VerifiedReader};
use tempfile::TempDir;

/// Deterministic content with variation: `size` bytes that nobody seeds by
/// hand, so the digest is not the digest of an obvious seed.
fn the_content(size: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(size);
    let mut state: u64 = 0x243F6A8885A308D3;
    while bytes.len() < size {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(size);
    bytes
}

/// How many files there are in a directory, or zero when it does not exist.
fn the_count_of(directory: &std::path::Path) -> usize {
    std::fs::read_dir(directory)
        .map(|entries| entries.count())
        .unwrap_or(0)
}

/// A source that declares its read sessions and whose open ALWAYS breaks,
/// the way a network breaks. The whole `get` is FORBIDDEN and it is
/// counted: the maintenance must never ask for it. The rest is delegated.
struct BrokenOpenSource {
    inner: FileBlobStore,
    gets: AtomicU64,
    opens: AtomicU64,
}

impl BrokenOpenSource {
    fn over(inner: FileBlobStore) -> Arc<Self> {
        Arc::new(Self {
            inner,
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

#[async_trait]
impl BlobStore for BrokenOpenSource {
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
        self.gets.fetch_add(1, Ordering::SeqCst);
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
        _digest: &ContentDigest,
        _request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        Err(BlobError::Unavailable(
            "the network between the stores broke".to_owned(),
        ))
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

/// A store that FORBIDS the verification and the whole read: the ceiling
/// must be applied before it is asked for a single one of those things. The
/// length of its metadata is the one it declares.
struct ForbiddenProbeDestination {
    inner: FileBlobStore,
    the_length: u64,
}

impl ForbiddenProbeDestination {
    /// The store with its (lying) length set beforehand.
    fn saying(inner: FileBlobStore, length: u64) -> Arc<Self> {
        Arc::new(Self {
            inner,
            the_length: length,
        })
    }
}

#[async_trait]
impl BlobStore for ForbiddenProbeDestination {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, _digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        panic!("the destination was probed whole before the ceiling was applied");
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
        _digest: &ContentDigest,
        _policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        panic!("the destination was verified before the ceiling was applied");
    }

    async fn length(&self, _digest: &ContentDigest) -> Result<u64, BlobError> {
        Ok(self.the_length)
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
        _digest: &ContentDigest,
        _request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        panic!("the destination was opened before the ceiling was applied");
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    async fn verify(&self, _digest: &ContentDigest) -> Result<(), BlobError> {
        panic!("the destination was verified before the ceiling was applied");
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        self.inner.reclaimer()
    }

    fn conditional(&self) -> Option<&dyn ConditionalBlob> {
        self.inner.conditional()
    }
}

/// A destination that LIES about its length: the metadata says small and the
/// real object is huge. The ceiling must stop the read DURING, not let the
/// whole object pass.
struct LyingLengthDestination {
    inner: FileBlobStore,
    the_length: u64,
}

impl LyingLengthDestination {
    fn over(inner: FileBlobStore, length: u64) -> Arc<Self> {
        Arc::new(Self {
            inner,
            the_length: length,
        })
    }
}

#[async_trait]
impl BlobStore for LyingLengthDestination {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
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

    async fn length(&self, _digest: &ContentDigest) -> Result<u64, BlobError> {
        Ok(self.the_length)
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

/// A source whose session serves ONE chunk and dies, the way a connection
/// dies in the middle of a transfer. The whole `get` is forbidden and it is
/// counted: a failure in the middle of a transfer is never rerouted.
struct MidBreakSource {
    inner: FileBlobStore,
    gets: AtomicU64,
}

impl MidBreakSource {
    fn over(inner: FileBlobStore) -> Arc<Self> {
        Arc::new(Self {
            inner,
            gets: AtomicU64::new(0),
        })
    }

    fn the_gets(&self) -> u64 {
        self.gets.load(Ordering::SeqCst)
    }
}

/// The session that serves the first chunk and dies.
struct MidBreakSession {
    info: ReadSessionInfo,
    chunks: Vec<bytes::Bytes>,
    served: usize,
}

#[async_trait]
impl BlobReadSession for MidBreakSession {
    fn the_info(&self) -> &ReadSessionInfo {
        &self.info
    }

    async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>, BlobError> {
        if self.served < self.chunks.len() {
            let chunk = self.chunks[self.served].clone();
            self.served += 1;
            return Ok(Some(chunk));
        }
        Err(BlobError::Unavailable(
            "the source died mid-transfer".to_owned(),
        ))
    }

    fn bytes_read(&self) -> u64 {
        self.chunks
            .iter()
            .take(self.served)
            .map(|chunk| chunk.len() as u64)
            .sum()
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        Ok(())
    }
}

#[async_trait]
impl BlobStore for MidBreakSource {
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
        self.gets.fetch_add(1, Ordering::SeqCst);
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
        _request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        let total = self.inner.length(digest).await?;
        // Two chunks and the death: the transfer arrives alive halfway and
        // dies there.
        let bytes = self.inner.read_range(digest, 0, total).await?;
        let half = bytes.len() / 2;
        Ok(Box::new(MidBreakSession {
            info: ReadSessionInfo {
                digest: digest.clone(),
                total_length: total,
                offset: 0,
                length: total,
            },
            chunks: vec![
                bytes::Bytes::copy_from_slice(&bytes[..half]),
                bytes::Bytes::copy_from_slice(&bytes[half..]),
            ],
            served: 0,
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

/// A destination whose session open fails from the N-th on: the
/// verification opens the first one, the restoration is left without the
/// second one, the way a network that falls between both behaves. The whole
/// `get` is forbidden and it is counted.
struct BreaksNthOpenDestination {
    inner: FileBlobStore,
    gets: AtomicU64,
    opens: AtomicU64,
    fail_open_from: u64,
}

impl BreaksNthOpenDestination {
    fn over(inner: FileBlobStore, fail_open_from: u64) -> Arc<Self> {
        Arc::new(Self {
            inner,
            gets: AtomicU64::new(0),
            opens: AtomicU64::new(0),
            fail_open_from,
        })
    }

    fn the_gets(&self) -> u64 {
        self.gets.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl BlobStore for BreaksNthOpenDestination {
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
        let open = self.opens.fetch_add(1, Ordering::SeqCst) + 1;
        if open >= self.fail_open_from {
            return Err(BlobError::Unavailable(
                "the network to the destination broke".to_owned(),
            ));
        }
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

/// A row of the journal, in memory: phase, fence and live claim.
struct JournalRow {
    phase: Phase,
    fence: u64,
    owner: Option<String>,
    token: Option<String>,
    lease_until: DateTime<Utc>,
}

/// The journal of locations in memory, with the lease and fence semantics
/// that the relocation demands: a take-over mints a new fence and token, the
/// same owner renews, another owner with a live claim is a conflict.
struct MemoryJournal {
    rows: Mutex<HashMap<String, JournalRow>>,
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

    /// The phase that the row of the digest says now.
    fn the_phase(&self, digest: &ContentDigest) -> Option<Phase> {
        self.rows
            .lock()
            .ok()
            .and_then(|rows| rows.get(&digest.to_string()).map(|row| row.phase))
    }

    /// Places a row in a phase, with no live claim: the scenario that needs
    /// to find the row where a previous operation left it.
    fn place_at(&self, digest: &ContentDigest, phase: Phase) {
        let mut rows = self.rows.lock().expect("the rows are not poisoned");
        rows.insert(
            digest.to_string(),
            JournalRow {
                phase,
                fence: 1,
                owner: None,
                token: None,
                lease_until: Utc::now() + chrono::Duration::hours(1),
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
        let row = rows.entry(digest.to_string()).or_insert(JournalRow {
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

/// The content ledger in memory: only what the relocation reads (the
/// holds).
struct MemoryLedger {
    holds: Mutex<Vec<ContentHold>>,
}

impl MemoryLedger {
    fn without_holds() -> Arc<Self> {
        Arc::new(Self {
            holds: Mutex::new(Vec::new()),
        })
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
            "this ledger opens no collection run",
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
            "this ledger closes no collection run",
        ))
    }

    async fn record_deletion(
        &self,
        _deletion: &hodei_catalog::GcDeletion,
    ) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable(
            "this ledger records no deletion: nothing here deletes",
        ))
    }

    async fn deletion_of(
        &self,
        _digest: &ContentDigest,
    ) -> Result<Option<hodei_catalog::GcDeletion>, CatalogError> {
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// Broken open: the transient failure never degrades into a materialized read.
// ---------------------------------------------------------------------------

/// The migration of an origin whose session open breaks the way a network
/// breaks fails typed and NEVER materializes the object with a `get`; the
/// destination stays empty and the origin intact.
#[tokio::test]
async fn a_transient_open_break_never_degrades_the_migration_to_a_materialized_read() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    let destination =
        Arc::new(FileBlobStore::new(tmp.path().join("destination")).expect("the destination"));
    source
        .put(&content)
        .await
        .expect("the origin holds the content");

    let broken = BrokenOpenSource::over(source);
    let migrator = Migrator::new(broken.clone(), destination.clone(), 1 << 20, 1 << 21);
    let place = migrator.reserve("acme").expect("a place for the migration");
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");

    assert_eq!(
        report.entries[0].moved,
        Moved::SourceFailed,
        "a transient open break is a typed failure, never a materialized copy"
    );
    assert_eq!(
        broken.the_gets(),
        0,
        "el mantenimiento jamás materializa el objeto: el get completo no ocurre"
    );
    assert!(
        !destination.the_path_of(&digest).exists(),
        "nothing reached the destination"
    );
    assert_eq!(
        the_count_of(&destination.the_staging_dir()),
        0,
        "no partial write remains in the staging"
    );
    broken.verify(&digest).await.expect("the origin is intact");
}

/// The repair of a damaged blob from a source whose session open breaks
/// fails typed and NEVER materializes the source with a `get`; the store
/// stays exactly as it was.
#[tokio::test]
async fn a_transient_open_break_never_degrades_the_repair_to_a_materialized_read() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let cas = Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the source holds the content");
    cas.put(&content).await.expect("the CAS holds the content");
    let damaged = b"rot that is not the content".to_vec();
    std::fs::write(cas.the_path_of(&digest), &damaged).expect("the blob is damaged");

    let broken = BrokenOpenSource::over(source);
    let repairer = Repairer::new(cas.clone(), broken.clone(), 1 << 20)
        .with_io_timeout(Duration::from_secs(30));
    let outcome = repairer.repair(&digest).await;

    assert_eq!(
        outcome,
        Err(RepairError::SourceFailed),
        "a transient open break is a typed failure, never a materialized read"
    );
    assert_eq!(
        broken.the_gets(),
        0,
        "el mantenimiento jamás materializa la fuente: el get completo no ocurre"
    );
    let still = std::fs::read(cas.the_path_of(&digest)).expect("the damaged blob is still there");
    assert_eq!(still, damaged, "the store is left exactly as it was");
    assert_eq!(
        the_count_of(&tmp.path().join("cas").join("quarantine")),
        0,
        "nothing was quarantined: no publication was ever close"
    );
    assert_eq!(
        the_count_of(&cas.the_staging_dir()),
        0,
        "no partial write remains in the staging"
    );
}

/// The verdict on the store itself, made by session, does not degrade into
/// the materialized verdict of the store when its open breaks: the failure
/// is typed and the source never gets read.
#[tokio::test]
async fn a_broken_open_in_the_store_is_a_refusal_not_its_materialized_verdict() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let cas_file = FileBlobStore::new(tmp.path().join("cas")).expect("the CAS");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the source holds the content");
    cas_file
        .put(&content)
        .await
        .expect("the CAS holds the content");
    let damaged = b"rot that is not the content".to_vec();
    std::fs::write(cas_file.the_path_of(&digest), &damaged).expect("the blob is damaged");

    let cas = BrokenOpenSource::over(
        FileBlobStore::new(tmp.path().join("cas")).expect("the CAS opens again"),
    );
    let counted = BrokenOpenSource::over(source);
    let repairer = Repairer::new(cas.clone(), counted.clone(), 1 << 20)
        .with_io_timeout(Duration::from_secs(30));
    let outcome = repairer.repair(&digest).await;

    assert_eq!(
        outcome,
        Err(RepairError::StoreFailed),
        "a broken open in the store refuses the judgment, it never takes its materialized verdict"
    );
    assert_eq!(
        counted.the_gets(),
        0,
        "the source is never asked: the repair stopped at the judgment"
    );
    let still =
        std::fs::read(cas_file.the_path_of(&digest)).expect("the damaged blob is still there");
    assert_eq!(still, damaged, "the store is left exactly as it was");
}

// ---------------------------------------------------------------------------
// The ceiling goes before the verification of the destination and lives DURING the read.
// ---------------------------------------------------------------------------

/// The ceiling is applied to the metadata of the destination BEFORE
/// verifying it: a destination above the cap is refused without it being
/// asked for a single verification or whole read, which this store forbids.
#[tokio::test]
async fn the_ceiling_of_the_destination_precedes_its_verification() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    let destination_file =
        FileBlobStore::new(tmp.path().join("destination")).expect("the destination");
    source
        .put(&content)
        .await
        .expect("the origin holds the content");

    let destination = ForbiddenProbeDestination::saying(destination_file, 8 * (1 << 20));
    let migrator = Migrator::new(Arc::new(source), destination.clone(), 1 << 20, 4 << 20);
    let place = migrator.reserve("acme").expect("a place for the migration");
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");

    assert_eq!(
        report.entries[0].moved,
        Moved::TooLarge { max: 1 << 20 },
        "the ceiling is applied to the metadata, before any verification"
    );
    assert_eq!(report.pending, 1, "the digest stays pending");
}

/// A destination that lies about its length (the metadata says small, the
/// object is huge) is stopped DURING the read: the bytes that pass the
/// ceiling end the verdict, and nothing is copied nor verified whole.
#[tokio::test]
async fn a_destination_that_lies_about_its_length_is_stopped_by_the_ceiling_of_the_read() {
    let huge = the_content(3 * 1024 * 1024);
    let digest = ContentDigest::of_bytes(&huge);
    let tmp = TempDir::new().expect("the temp dir");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    let destination_file =
        FileBlobStore::new(tmp.path().join("destination")).expect("the destination");
    destination_file
        .put(&huge)
        .await
        .expect("the destination holds the huge object");

    let destination = LyingLengthDestination::over(destination_file, 10);
    let migrator = Migrator::new(Arc::new(source), destination.clone(), 1 << 20, 4 << 20);
    let place = migrator.reserve("acme").expect("a place for the migration");
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");

    assert_eq!(
        report.entries[0].moved,
        Moved::TooLarge { max: 1 << 20 },
        "the ceiling stops the read while the bytes pass, never after"
    );
}

// ---------------------------------------------------------------------------
// The restoration of the relocation: the fallback belongs to the open, and
// only to the open of a store that does not declare sessions.
// ---------------------------------------------------------------------------

/// The rollback restores the origin from the destination; if the open of the
/// restoration breaks the way a network breaks, the restoration fails and
/// NEVER copies materialized: the origin stays intact, the phase does not
/// advance and the destination is not read whole.
#[tokio::test]
async fn a_restore_whose_open_breaks_never_falls_back_to_a_materialized_copy() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let origin_file = FileBlobStore::new(tmp.path().join("origin")).expect("the origin");
    let destination_file =
        FileBlobStore::new(tmp.path().join("destination")).expect("the destination");
    destination_file
        .put(&content)
        .await
        .expect("the destination holds the content");

    let destination = BreaksNthOpenDestination::over(destination_file, 3);
    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    let ledger = MemoryLedger::without_holds();
    let relocator = Relocator::new(
        Arc::new(FileBlobStore::new(tmp.path().join("origin")).expect("the origin opens again")),
        destination.clone(),
        journal.clone() as Arc<dyn LocationJournal>,
        ledger as Arc<dyn ContentLedger>,
        1 << 20,
    )
    .with_lease(Duration::from_secs(90));

    // The switch leaves the reads on the destination, with the origin intact.
    // The broken open is the THIRD one: the first is spent by the switch
    // when it verifies the destination, the second by the rollback when it
    // verifies it again, and the third --the one of the restoration-- is
    // the one that breaks.
    let place = relocator.reserve("acme").expect("a place");
    let switched = relocator
        .relocate(
            &place,
            RelocateOperation::Switch,
            std::slice::from_ref(&digest),
        )
        .await
        .expect("the switch runs");
    assert!(
        switched.entries[0].result.is_done(),
        "the switch succeeds: {switched:?}"
    );
    assert_eq!(
        journal.the_phase(&digest),
        Some(Phase::Switched),
        "the row is switched before the rollback"
    );

    let rolled = relocator
        .relocate(
            &place,
            RelocateOperation::Rollback,
            std::slice::from_ref(&digest),
        )
        .await
        .expect("the rollback runs");

    assert_eq!(
        rolled.entries[0].result,
        Relocated::OriginFailed,
        "a broken open in the restore is a typed failure, never a materialized copy"
    );
    assert_eq!(
        destination.the_gets(),
        0,
        "el destino jamás se materializa: el get completo no ocurre"
    );
    assert_eq!(
        journal.the_phase(&digest),
        Some(Phase::Switched),
        "the phase never advanced: the reads stay on the destination"
    );
    assert!(
        !origin_file.the_path_of(&digest).exists(),
        "the origin is untouched: no partial copy was published there"
    );
}

// ---------------------------------------------------------------------------
// Half of a transfer: the doctrine is kept, with no reroute ever.
// ---------------------------------------------------------------------------

/// A source that dies in the middle of a transfer is the verdict, never a
/// reroute into a materialized read: the destination stays empty, the
/// staging without half writes and the origin intact.
#[tokio::test]
async fn a_source_that_breaks_mid_transfer_is_never_rerouted() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    let destination =
        Arc::new(FileBlobStore::new(tmp.path().join("destination")).expect("the destination"));
    source
        .put(&content)
        .await
        .expect("the origin holds the content");

    let mid_break = MidBreakSource::over(source);
    let migrator = Migrator::new(mid_break.clone(), destination.clone(), 1 << 20, 4 << 20);
    let place = migrator.reserve("acme").expect("a place for the migration");
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");

    assert_eq!(
        report.entries[0].moved,
        Moved::SourceFailed,
        "a mid-transfer break is the verdict, never a re-route"
    );
    assert_eq!(
        mid_break.the_gets(),
        0,
        "el fallo a mitad de sesión no se re-ruta: el get completo no ocurre"
    );
    assert!(
        !destination.the_path_of(&digest).exists(),
        "nothing was published under the digest"
    );
    assert_eq!(
        the_count_of(&destination.the_staging_dir()),
        0,
        "no partial write remains in the staging"
    );
    mid_break
        .verify(&digest)
        .await
        .expect("the origin is intact");
}

/// A source that dies in the middle of the repair leaves the store exactly as
/// it was: the damaged blob stays in its place, nothing is quarantined,
/// nothing is published and the staging stays empty.
#[tokio::test]
async fn a_source_that_breaks_mid_transfer_leaves_the_repair_exactly_as_it_was() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let cas = Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the source holds the content");

    let mid_break = MidBreakSource::over(source);
    let repairer = Repairer::new(cas.clone(), mid_break.clone(), 1 << 20)
        .with_io_timeout(Duration::from_secs(30));
    let outcome = repairer.repair(&digest).await;

    assert_eq!(
        outcome,
        Err(RepairError::SourceFailed),
        "a mid-transfer break is the verdict, never a re-route"
    );
    assert_eq!(
        mid_break.the_gets(),
        0,
        "el fallo a mitad de sesión no se re-ruta: el get completo no ocurre"
    );
    assert!(
        !cas.the_path_of(&digest).exists(),
        "nothing was published under the digest"
    );
    assert_eq!(
        the_count_of(&tmp.path().join("cas").join("quarantine")),
        0,
        "nothing was quarantined"
    );
    assert_eq!(
        the_count_of(&cas.the_staging_dir()),
        0,
        "no partial write remains in the staging"
    );
}

/// The verdict of the repair keeps its names: the damaged is quarantined and
/// published verified when the source is healthy, to prove that the cases
/// above fail for what they say and not for something else.
#[tokio::test]
async fn a_healthy_repair_still_quarantines_and_publishes_verified_bytes() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let cas = Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the source holds the content");
    cas.put(&content).await.expect("the CAS holds the content");
    std::fs::write(cas.the_path_of(&digest), b"rot that is not the content")
        .expect("the blob is damaged");

    let repairer = Repairer::new(cas.clone(), Arc::new(source), 1 << 20)
        .with_io_timeout(Duration::from_secs(30));
    let outcome = repairer.repair(&digest).await.expect("the repair succeeds");

    match outcome {
        RepairOutcome::Repaired {
            was, bytes_written, ..
        } => {
            assert_eq!(was, Was::Corrupt, "the blob was damaged");
            assert_eq!(bytes_written, content.len() as u64);
        }
        other => panic!("expected a repaired receipt, got {other:?}"),
    }
    cas.verify(&digest)
        .await
        .expect("the blob verifies after the repair");
}

// ---------------------------------------------------------------------------
// The maintenance class of the joint budget: the movements of the
// maintenance spend THEIR turns, and do not displace the interactive traffic.
// ---------------------------------------------------------------------------

/// A small and deterministic joint budget: a single maintenance turn, zero
/// wait, so that a saturation refuses at once.
fn a_joint_budget() -> hodei_artifacts_api::upload_budget::UploadBudget {
    use hodei_artifacts_api::upload_budget::{BudgetProfile, DataPlaneLimits};
    hodei_artifacts_api::upload_budget::UploadBudget::the_joint_budget(
        hodei_artifacts_api::upload_budget::UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 4096,
            max_in_flight_bytes: 64 * 1024 * 4,
            max_concurrent_uploads: 2,
            acquire_timeout: Duration::ZERO,
            retry_after_secs: 1,
        },
        DataPlaneLimits {
            profile: BudgetProfile::Balanced,
            max_concurrent_validations: 1,
            max_multipart_sessions: 2,
            max_multipart_bytes: 1024 * 1024,
            max_maintenance_transfers: 1,
            max_maintenance_bytes: 256 * 1024,
            max_concurrent_per_account: 0,
            max_spool_bytes: 0,
            replicas: 1,
            per_replica_bytes: 64 * 1024 * 4,
        },
    )
}

#[tokio::test]
async fn the_scrub_draws_the_maintenance_class_and_defers_before_read_when_saturated() {
    let tmp = TempDir::new().expect("the temp dir");
    let inner = FileBlobStore::new(tmp.path().join("cas")).expect("the CAS");
    inner
        .put(&the_content(4096))
        .await
        .expect("the blob is stored");
    let store = BrokenOpenSource::over(inner);
    let ledger = MemoryLedger::without_holds();
    let budget = a_joint_budget();
    let scrubber = Scrubber::new(ledger, store.clone(), Duration::from_secs(60))
        .expect("the scrubber")
        .with_maintenance_budget(budget.clone());
    let _held = budget
        .acquire_maintenance(hodei_hub::blob::READ_CHUNK_BYTES)
        .await
        .expect("the maintenance class admits its holder");

    let result = scrubber.run().await;
    assert!(matches!(result, Err(RecoveryError::Deferred)));
    assert_eq!(store.the_opens(), 0);
    assert_eq!(store.the_gets(), 0);

    drop(_held);
    assert!(matches!(scrubber.run().await, Err(RecoveryError::Store(_))));
    assert_eq!(store.the_opens(), 1);
    assert_eq!(store.the_gets(), 0);
    budget
        .acquire_maintenance(hodei_hub::blob::READ_CHUNK_BYTES)
        .await
        .expect("the maintenance slot is released after the read fails");
}

/// The migration draws the maintenance class: with the only turn taken, the
/// transfer is not admitted and is asked for again; with the turn free, it
/// migrates and the turn goes back to its pulse.
#[tokio::test]
async fn the_migration_draws_the_maintenance_class_and_defers_when_it_is_saturated() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    let destination =
        Arc::new(FileBlobStore::new(tmp.path().join("destination")).expect("the destination"));
    source
        .put(&content)
        .await
        .expect("the origin holds the content");

    let budget = a_joint_budget();
    let migrator = Migrator::new(Arc::new(source), destination.clone(), 1 << 20, 4 << 20)
        .with_maintenance_budget(budget.clone());
    let place = migrator.reserve("acme").expect("a place for the migration");

    // The maintenance turn is taken: the migration is deferred, and
    // nothing moves.
    let held = budget
        .acquire_maintenance(hodei_hub::blob::READ_CHUNK_BYTES)
        .await
        .expect("the class admits its own holder");
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");
    assert_eq!(
        report.entries[0].moved,
        Moved::Deferred,
        "a saturated maintenance class defers the transfer, it never bypasses its turn"
    );
    assert!(
        !destination.the_path_of(&digest).exists(),
        "nothing moved while the class was saturated"
    );
    drop(held);

    // The free turn: the migration passes, and the turn goes back to its pulse.
    let pulse_before = budget.the_budget_pulse();
    assert_eq!(pulse_before.available_maintenance_transfers, Some(1));
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");
    assert_eq!(
        report.entries[0].moved,
        Moved::Migrated {
            bytes: content.len() as u64
        },
        "a free maintenance class admits the transfer"
    );
    let pulse_after = budget.the_budget_pulse();
    assert_eq!(
        pulse_after.available_maintenance_transfers,
        Some(1),
        "the turn comes back when the transfer dies"
    );
    assert_eq!(
        pulse_after.available_pool_bytes, pulse_before.available_pool_bytes,
        "the streaming window of the transfer comes back with it"
    );
}

/// The repair draws the maintenance class: with the only turn taken it
/// answers `Deferred` and the store stays exactly as it was.
#[tokio::test]
async fn the_repair_draws_the_maintenance_class_and_defers_when_it_is_saturated() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let cas = Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the source holds the content");
    cas.put(&content).await.expect("the CAS holds the content");
    let damaged = b"rot that is not the content".to_vec();
    std::fs::write(cas.the_path_of(&digest), &damaged).expect("the blob is damaged");

    let budget = a_joint_budget();
    let repairer = Repairer::new(cas.clone(), Arc::new(source), 1 << 20)
        .with_io_timeout(Duration::from_secs(30))
        .with_maintenance_budget(budget.clone());

    let held = budget
        .acquire_maintenance(hodei_hub::blob::READ_CHUNK_BYTES)
        .await
        .expect("the class admits its own holder");
    let outcome = repairer.repair(&digest).await;
    assert_eq!(
        outcome,
        Err(RepairError::Deferred),
        "a saturated maintenance class defers the repair, it never bypasses its turn"
    );
    let still = std::fs::read(cas.the_path_of(&digest)).expect("the damaged blob is still there");
    assert_eq!(still, damaged, "the store is left exactly as it was");
    assert_eq!(
        the_count_of(&tmp.path().join("cas").join("quarantine")),
        0,
        "nothing was quarantined while the class was saturated"
    );
    drop(held);
    // The free turn: the repair passes and publishes verified.
    let outcome = repairer.repair(&digest).await;
    assert!(
        matches!(outcome, Ok(RepairOutcome::Repaired { .. })),
        "a free maintenance class admits the repair: {outcome:?}"
    );
    cas.verify(&digest)
        .await
        .expect("the blob verifies after the repair");
}

/// The relocation draws the maintenance class: with the only turn taken the
/// digest is deferred, and the row of the journal is not touched.
#[tokio::test]
async fn the_relocation_draws_the_maintenance_class_and_defers_when_it_is_saturated() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let origin = FileBlobStore::new(tmp.path().join("origin")).expect("the origin");
    let destination_file =
        FileBlobStore::new(tmp.path().join("destination")).expect("the destination");
    destination_file
        .put(&content)
        .await
        .expect("the destination holds the content");

    let budget = a_joint_budget();
    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    let ledger = MemoryLedger::without_holds();
    let relocator = Relocator::new(
        Arc::new(origin),
        Arc::new(destination_file),
        journal.clone() as Arc<dyn LocationJournal>,
        ledger as Arc<dyn ContentLedger>,
        1 << 20,
    )
    .with_lease(Duration::from_secs(90))
    .with_maintenance_budget(budget.clone());

    let held = budget
        .acquire_maintenance(hodei_hub::blob::READ_CHUNK_BYTES)
        .await
        .expect("the class admits its own holder");
    let place = relocator.reserve("acme").expect("a place");
    let report = relocator
        .relocate(
            &place,
            RelocateOperation::Switch,
            std::slice::from_ref(&digest),
        )
        .await
        .expect("the relocation runs");
    assert_eq!(
        report.entries[0].result,
        Relocated::Deferred,
        "a saturated maintenance class defers the digest, it never bypasses its turn"
    );
    assert_eq!(
        journal.the_phase(&digest),
        Some(Phase::Origin),
        "no phase advanced while the class was saturated: the row waits where it was"
    );
    drop(held);
}

// ---------------------------------------------------------------------------
// Every maintenance verification is bounded: the bytes are hashed as they
// pass, the ceiling applies DURING the read, and the verdict is not
// degraded.
// ---------------------------------------------------------------------------

/// The session that counts the bytes it serves: a read session materializes
/// nothing, and the counter says so.
struct CountingSession {
    inner: Box<dyn BlobReadSession>,
    served: Arc<AtomicU64>,
}

#[async_trait]
impl BlobReadSession for CountingSession {
    fn the_info(&self) -> &ReadSessionInfo {
        self.inner.the_info()
    }

    async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>, BlobError> {
        let chunk = self.inner.next_chunk().await?;
        if let Some(chunk) = &chunk {
            self.served.fetch_add(chunk.len() as u64, Ordering::SeqCst);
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

/// A store that COUNTS what the maintenance asks of it: the bytes it
/// materializes (a whole-object read) and the verifications taken through
/// the generic route (the store's own `verify`, which promises no ceiling).
/// A read session materializes nothing: the bytes are hashed as they pass.
struct CountingStore {
    inner: FileBlobStore,
    materialized: AtomicU64,
    verifies: AtomicU64,
    served: Arc<AtomicU64>,
}

impl CountingStore {
    fn over(inner: FileBlobStore) -> Arc<Self> {
        Arc::new(Self {
            inner,
            materialized: AtomicU64::new(0),
            verifies: AtomicU64::new(0),
            served: Arc::new(AtomicU64::new(0)),
        })
    }

    /// The bytes the maintenance brought to memory.
    fn the_materialized(&self) -> u64 {
        self.materialized.load(Ordering::SeqCst)
    }

    /// The times the store's own generic verdict was asked for.
    fn the_verifies(&self) -> u64 {
        self.verifies.load(Ordering::SeqCst)
    }

    /// The bytes that came out through the read sessions.
    fn the_served(&self) -> u64 {
        self.served.load(Ordering::SeqCst)
    }

    /// The whole object, brought to memory and counted: what the generic
    /// verdict of a store does, and what the test has to see.
    async fn the_whole_object(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        let bytes = self.inner.get_with(digest, ReadPolicy::Trust).await?;
        self.materialized
            .fetch_add(bytes.len() as u64, Ordering::SeqCst);
        Ok(bytes)
    }
}

#[async_trait]
impl BlobStore for CountingStore {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        let bytes = self.the_whole_object(digest).await?;
        let found = ContentDigest::of_bytes(&bytes);
        if &found == digest {
            Ok(bytes)
        } else {
            Err(BlobError::Corrupted {
                expected: digest.clone(),
                found,
            })
        }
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
        let bytes = self.the_whole_object(digest).await?;
        if policy == ReadPolicy::Verify {
            let found = ContentDigest::of_bytes(&bytes);
            if &found != digest {
                return Err(BlobError::Corrupted {
                    expected: digest.clone(),
                    found,
                });
            }
        }
        Ok(bytes)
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
        let inner = self.inner.open_read(digest, request).await?;
        Ok(Box::new(CountingSession {
            inner,
            served: Arc::clone(&self.served),
        }))
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    /// The store's own generic verdict: it brings the whole object to memory
    /// and counts it, which is exactly what the test has to observe.
    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.verifies.fetch_add(1, Ordering::SeqCst);
        let bytes = self.the_whole_object(digest).await?;
        let found = ContentDigest::of_bytes(&bytes);
        if &found == digest {
            Ok(())
        } else {
            Err(BlobError::Corrupted {
                expected: digest.clone(),
                found,
            })
        }
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        self.inner.reclaimer()
    }

    fn conditional(&self) -> Option<&dyn ConditionalBlob> {
        self.inner.conditional()
    }
}

/// The session that publishes bytes that are NOT the ones of the digest: the
/// destination keeps the good content and replaces it with another one. A
/// destination like this is what a readback verification exists to catch.
struct DamagingSession {
    inner: Box<dyn BlobWriteSession>,
    path: std::path::PathBuf,
    written: Vec<u8>,
}

#[async_trait]
impl BlobWriteSession for DamagingSession {
    async fn append(&mut self, chunk: &[u8]) -> Result<(), BlobError> {
        self.written.extend_from_slice(chunk);
        self.inner.append(chunk).await
    }

    async fn commit(&mut self, expectation: CommitExpectation) -> Result<ContentDigest, BlobError> {
        let stored = self.inner.commit(expectation).await?;
        let damaged: Vec<u8> = self.written.iter().map(|byte| byte ^ 0xFF).collect();
        std::fs::write(&self.path, damaged)
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        Ok(stored)
    }

    async fn abort(&mut self) -> Result<(), BlobError> {
        self.inner.abort().await
    }

    fn bytes_written(&self) -> u64 {
        self.inner.bytes_written()
    }

    fn the_digest(&self) -> ContentDigest {
        self.inner.the_digest()
    }

    fn the_staging_path(&self) -> Option<&std::path::Path> {
        self.inner.the_staging_path()
    }
}

/// A destination that PUBLISHES damaged bytes: the commit writes the good
/// content and then replaces it with one that does not hash to its digest.
/// It counts the bytes it materializes and the generic verifications it is
/// asked for.
struct DamagingPublisher {
    inner: FileBlobStore,
    materialized: AtomicU64,
    verifies: AtomicU64,
}

impl DamagingPublisher {
    fn over(inner: FileBlobStore) -> Arc<Self> {
        Arc::new(Self {
            inner,
            materialized: AtomicU64::new(0),
            verifies: AtomicU64::new(0),
        })
    }

    fn the_materialized(&self) -> u64 {
        self.materialized.load(Ordering::SeqCst)
    }

    /// The whole object, brought to memory and counted.
    async fn the_whole_object(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        let bytes = self.inner.get_with(digest, ReadPolicy::Trust).await?;
        self.materialized
            .fetch_add(bytes.len() as u64, Ordering::SeqCst);
        Ok(bytes)
    }
}

#[async_trait]
impl BlobStore for DamagingPublisher {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        let bytes = self.inner.get(digest).await?;
        self.materialized
            .fetch_add(bytes.len() as u64, Ordering::SeqCst);
        Ok(bytes)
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
        let inner = self.inner.begin_declared(expected).await?;
        Ok(Box::new(DamagingSession {
            inner,
            path: self.inner.the_path_of(expected),
            written: Vec::new(),
        }))
    }

    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        let bytes = self.inner.get_with(digest, policy).await?;
        self.materialized
            .fetch_add(bytes.len() as u64, Ordering::SeqCst);
        Ok(bytes)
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
        self.inner.open_read(digest, request).await
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.verifies.fetch_add(1, Ordering::SeqCst);
        let bytes = self.the_whole_object(digest).await?;
        let found = ContentDigest::of_bytes(&bytes);
        if &found == digest {
            Ok(())
        } else {
            Err(BlobError::Corrupted {
                expected: digest.clone(),
                found,
            })
        }
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        self.inner.reclaimer()
    }

    fn conditional(&self) -> Option<&dyn ConditionalBlob> {
        self.inner.conditional()
    }
}

/// A destination that SERVES more bytes than it holds: the body of a session
/// is the stored content plus a padding. A verification with a ceiling has
/// to stop at the ceiling, without reading the whole body.
struct OversizedBodyStore {
    inner: FileBlobStore,
    padding: usize,
    materialized: AtomicU64,
    served: Arc<AtomicU64>,
}

impl OversizedBodyStore {
    fn over(inner: FileBlobStore, padding: usize) -> Arc<Self> {
        Arc::new(Self {
            inner,
            padding,
            materialized: AtomicU64::new(0),
            served: Arc::new(AtomicU64::new(0)),
        })
    }

    fn the_materialized(&self) -> u64 {
        self.materialized.load(Ordering::SeqCst)
    }

    fn the_served(&self) -> u64 {
        self.served.load(Ordering::SeqCst)
    }

    /// The whole object, brought to memory and counted.
    async fn the_whole_object(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        let bytes = self.inner.get_with(digest, ReadPolicy::Trust).await?;
        self.materialized
            .fetch_add(bytes.len() as u64, Ordering::SeqCst);
        Ok(bytes)
    }
}

/// The session that serves the padded body, counting the bytes that come
/// out.
struct OversizedSession {
    info: ReadSessionInfo,
    body: Vec<u8>,
    served: usize,
    counter: Arc<AtomicU64>,
}

#[async_trait]
impl BlobReadSession for OversizedSession {
    fn the_info(&self) -> &ReadSessionInfo {
        &self.info
    }

    async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>, BlobError> {
        if self.served >= self.body.len() {
            return Ok(None);
        }
        let end = (self.served + READ_CHUNK_BYTES).min(self.body.len());
        let chunk = bytes::Bytes::copy_from_slice(&self.body[self.served..end]);
        self.served = end;
        self.counter.fetch_add(chunk.len() as u64, Ordering::SeqCst);
        Ok(Some(chunk))
    }

    fn bytes_read(&self) -> u64 {
        self.served as u64
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        Ok(())
    }
}

#[async_trait]
impl BlobStore for OversizedBodyStore {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        let bytes = self.the_whole_object(digest).await?;
        let found = ContentDigest::of_bytes(&bytes);
        if &found == digest {
            Ok(bytes)
        } else {
            Err(BlobError::Corrupted {
                expected: digest.clone(),
                found,
            })
        }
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
        let bytes = self.the_whole_object(digest).await?;
        if policy == ReadPolicy::Verify {
            let found = ContentDigest::of_bytes(&bytes);
            if &found != digest {
                return Err(BlobError::Corrupted {
                    expected: digest.clone(),
                    found,
                });
            }
        }
        Ok(bytes)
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
        _request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        let stored = self.inner.get(digest).await?;
        let mut body = stored.clone();
        body.resize(stored.len() + self.padding, 0);
        let total = body.len() as u64;
        Ok(Box::new(OversizedSession {
            info: ReadSessionInfo {
                digest: digest.clone(),
                total_length: total,
                offset: 0,
                length: total,
            },
            body,
            served: 0,
            counter: Arc::clone(&self.served),
        }))
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        let bytes = self.inner.get(digest).await?;
        self.materialized
            .fetch_add(bytes.len() as u64, Ordering::SeqCst);
        let found = ContentDigest::of_bytes(&bytes);
        if &found == digest {
            Ok(())
        } else {
            Err(BlobError::Corrupted {
                expected: digest.clone(),
                found,
            })
        }
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        self.inner.reclaimer()
    }

    fn conditional(&self) -> Option<&dyn ConditionalBlob> {
        self.inner.conditional()
    }
}

/// The readback of a migration does NOT bring the whole object to memory:
/// the bytes are hashed as they pass through the read session. The store
/// that counts them says so, and the counter does not grow.
#[tokio::test]
async fn the_readback_of_a_migration_never_materializes_the_object() {
    let content = the_content(64 * 1024);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the origin holds the content");
    let destination = CountingStore::over(
        FileBlobStore::new(tmp.path().join("destination")).expect("the destination"),
    );

    let migrator = Migrator::new(
        Arc::new(source),
        destination.clone() as Arc<dyn BlobStore>,
        1 << 20,
        4 << 20,
    );
    let place = migrator.reserve("acme").expect("a place for the migration");
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");

    assert_eq!(
        report.entries[0].moved,
        Moved::Migrated {
            bytes: content.len() as u64
        },
        "the copy was published and verified"
    );
    assert_eq!(
        destination.the_materialized(),
        0,
        "the readback materialized the object: {} bytes came to memory",
        destination.the_materialized()
    );
    assert_eq!(
        destination.the_verifies(),
        0,
        "the readback asked the store for its own verdict instead of reading the bytes"
    );
    assert!(
        destination.the_served() >= content.len() as u64,
        "the bytes were read through the session"
    );
}

/// A destination that publishes bytes that are not the ones of its digest
/// keeps the DAMAGED verdict: the migration is not given as good, and the
/// verification did not bring the whole object to memory either.
#[tokio::test]
async fn a_damaged_destination_is_still_damaged_and_the_migration_is_not_given_as_good() {
    let content = the_content(64 * 1024);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the origin holds the content");
    let destination = DamagingPublisher::over(
        FileBlobStore::new(tmp.path().join("destination")).expect("the destination"),
    );

    let migrator = Migrator::new(
        Arc::new(source),
        destination.clone() as Arc<dyn BlobStore>,
        1 << 20,
        4 << 20,
    );
    let place = migrator.reserve("acme").expect("a place for the migration");
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");

    assert_eq!(
        report.entries[0].moved,
        Moved::DestinationDamaged,
        "the copy the destination published does not hash to the digest: the verdict stays damaged"
    );
    assert!(
        !report.entries[0].moved.is_verified(),
        "a damaged copy is never a verified one"
    );
    assert_eq!(
        destination.the_materialized(),
        0,
        "the readback materialized the object: {} bytes came to memory",
        destination.the_materialized()
    );
}

/// A copy ABOVE the ceiling stops with the verdict of the ceiling: the read
/// stops while the bytes pass, and the path does not mistake it for
/// "correct".
#[tokio::test]
async fn a_copy_above_the_ceiling_stops_the_readback_with_the_ceiling_verdict() {
    let content = the_content(64 * 1024);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the origin holds the content");
    // The destination serves the stored content PLUS a padding: the body
    // that is read is bigger than the ceiling, and the ceiling has to stop
    // the read.
    let destination = OversizedBodyStore::over(
        FileBlobStore::new(tmp.path().join("destination")).expect("the destination"),
        2 * 1024 * 1024,
    );

    let migrator = Migrator::new(
        Arc::new(source),
        destination.clone() as Arc<dyn BlobStore>,
        1 << 20,
        4 << 20,
    );
    let place = migrator.reserve("acme").expect("a place for the migration");
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");

    assert_eq!(
        report.entries[0].moved,
        Moved::TooLarge { max: 1 << 20 },
        "the ceiling is the verdict of a copy above it: never a good copy, never a corrupt one"
    );
    assert!(
        !report.entries[0].moved.is_verified(),
        "a copy above the ceiling is never a verified one"
    );
    assert_eq!(
        destination.the_materialized(),
        0,
        "the readback materialized the object: {} bytes came to memory",
        destination.the_materialized()
    );
    assert!(
        destination.the_served() <= (1 << 20) + READ_CHUNK_BYTES as u64,
        "the read stopped at the ceiling: {} bytes were served",
        destination.the_served()
    );
}

/// The repair reads its copy back by bytes: the store that counts it sees
/// not a single materialized byte, and the repair is published verified.
#[tokio::test]
async fn the_readback_of_a_repair_never_materializes_the_object() {
    let content = the_content(64 * 1024);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let cas = CountingStore::over(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the source holds the content");
    cas.put(&content).await.expect("the CAS holds the content");
    let damaged = b"rot that is not the content".to_vec();
    std::fs::write(cas.inner.the_path_of(&digest), &damaged).expect("the blob is damaged");

    let repairer = Repairer::new(cas.clone() as Arc<dyn BlobStore>, Arc::new(source), 1 << 20)
        .with_io_timeout(Duration::from_secs(30));
    let outcome = repairer.repair(&digest).await.expect("the repair succeeds");

    assert!(
        matches!(outcome, RepairOutcome::Repaired { .. }),
        "the repair published verified bytes: {outcome:?}"
    );
    assert_eq!(
        cas.the_materialized(),
        0,
        "the readback materialized the object: {} bytes came to memory",
        cas.the_materialized()
    );
    assert_eq!(
        cas.the_verifies(),
        0,
        "the readback asked the store for its own verdict instead of reading the bytes"
    );
}

/// A repair that publishes bytes that are NOT the ones of the digest is not
/// given as good: the verdict stays the one of a store that does not hold
/// what it says it holds.
#[tokio::test]
async fn a_repair_that_publishes_damaged_bytes_is_not_given_as_good() {
    let content = the_content(64 * 1024);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let cas = DamagingPublisher::over(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the source holds the content");
    cas.put(&content).await.expect("the CAS holds the content");
    let damaged = b"rot that is not the content".to_vec();
    std::fs::write(cas.inner.the_path_of(&digest), &damaged).expect("the blob is damaged");

    let repairer = Repairer::new(cas.clone() as Arc<dyn BlobStore>, Arc::new(source), 1 << 20)
        .with_io_timeout(Duration::from_secs(30));
    let outcome = repairer.repair(&digest).await;

    assert!(
        !matches!(outcome, Ok(RepairOutcome::Repaired { .. })),
        "a repair that publishes bytes that do not hash to the digest is never a repair: {outcome:?}"
    );
    assert_eq!(
        cas.the_materialized(),
        0,
        "the readback materialized the object: {} bytes came to memory",
        cas.the_materialized()
    );
}

/// The rollback decides whether the reads go back to the origin by what the
/// origin holds: the decision is made by bytes, with the ceiling in the
/// middle, and the origin is not materialized to take it.
#[tokio::test]
async fn the_rollback_judges_the_origin_by_bytes_and_never_materializes_it() {
    let content = the_content(64 * 1024);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let origin =
        CountingStore::over(FileBlobStore::new(tmp.path().join("origin")).expect("the origin"));
    origin
        .put(&content)
        .await
        .expect("the origin holds the content");
    let destination = FileBlobStore::new(tmp.path().join("destination")).expect("the destination");
    destination
        .put(&content)
        .await
        .expect("the destination holds the content");

    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    journal.place_at(&digest, Phase::Switched);
    let ledger = MemoryLedger::without_holds();
    let relocator = Relocator::new(
        origin.clone() as Arc<dyn BlobStore>,
        Arc::new(destination),
        journal.clone() as Arc<dyn LocationJournal>,
        ledger as Arc<dyn ContentLedger>,
        1 << 20,
    )
    .with_lease(Duration::from_secs(90));

    let place = relocator.reserve("acme").expect("a place");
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
        "the origin holds the bytes: the reads go back to it"
    );
    assert_eq!(
        origin.the_materialized(),
        0,
        "the rollback materialized the origin: {} bytes came to memory",
        origin.the_materialized()
    );
    assert_eq!(
        origin.the_verifies(),
        0,
        "the rollback asked the store for its own verdict instead of reading the bytes"
    );
}

/// An origin ABOVE the ceiling is neither a good origin nor a damaged one:
/// it is the verdict of the ceiling, and the rollback does not proceed with
/// it.
#[tokio::test]
async fn a_rollback_over_an_origin_above_the_ceiling_is_the_ceiling_verdict() {
    let content = the_content(2 * 1024 * 1024);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let origin = FileBlobStore::new(tmp.path().join("origin")).expect("the origin");
    origin
        .put(&content)
        .await
        .expect("the origin holds the content");
    let destination = FileBlobStore::new(tmp.path().join("destination")).expect("the destination");
    destination
        .put(&content)
        .await
        .expect("the destination holds the content");

    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    journal.place_at(&digest, Phase::Switched);
    let ledger = MemoryLedger::without_holds();
    let relocator = Relocator::new(
        Arc::new(origin),
        Arc::new(destination),
        journal.clone() as Arc<dyn LocationJournal>,
        ledger as Arc<dyn ContentLedger>,
        1 << 20,
    )
    .with_lease(Duration::from_secs(90));

    let place = relocator.reserve("acme").expect("a place");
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
        Relocated::TooLarge { max: 1 << 20 },
        "an origin above the ceiling is the ceiling's own verdict, never a rollback"
    );
    assert_eq!(
        journal.the_phase(&digest),
        Some(Phase::Switched),
        "the reads stay where they were: no phase advanced over a copy above the ceiling"
    );
}

/// The restore of the rollback reads the copy back from the origin by bytes:
/// the origin is not materialized to check what it has just published.
#[tokio::test]
async fn the_restored_copy_is_read_back_without_materializing_the_origin() {
    let content = the_content(64 * 1024);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let origin =
        CountingStore::over(FileBlobStore::new(tmp.path().join("origin")).expect("the origin"));
    let destination = FileBlobStore::new(tmp.path().join("destination")).expect("the destination");
    destination
        .put(&content)
        .await
        .expect("the destination holds the content");

    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    journal.place_at(&digest, Phase::Switched);
    let ledger = MemoryLedger::without_holds();
    let relocator = Relocator::new(
        origin.clone() as Arc<dyn BlobStore>,
        Arc::new(destination),
        journal.clone() as Arc<dyn LocationJournal>,
        ledger as Arc<dyn ContentLedger>,
        1 << 20,
    )
    .with_lease(Duration::from_secs(90));

    let place = relocator.reserve("acme").expect("a place");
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
        "the copy came back and the reads went back to the origin"
    );
    assert_eq!(
        origin.the_materialized(),
        0,
        "the restored copy was materialized to be checked: {} bytes came to memory",
        origin.the_materialized()
    );
    assert_eq!(
        origin.the_verifies(),
        0,
        "the restored copy was checked with the store's own verdict instead of reading the bytes"
    );
}

/// The proof `LocatedStore::open_read` takes of the first candidate is NOT
/// the store's generic verdict: the bytes are hashed as they pass through
/// the session, under a declared ceiling.
#[tokio::test]
async fn the_proof_of_the_first_candidate_does_not_use_the_generic_verdict() {
    let content = the_content(64 * 1024);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let origin = FileBlobStore::new(tmp.path().join("origin")).expect("the origin");
    let destination = CountingStore::over(
        FileBlobStore::new(tmp.path().join("destination")).expect("the destination"),
    );
    destination
        .put(&content)
        .await
        .expect("the destination holds the content");

    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    journal.place_at(&digest, Phase::Switched);
    let store = LocatedStore::new(
        Arc::new(origin),
        destination.clone() as Arc<dyn BlobStore>,
        journal.clone() as Arc<dyn LocationJournal>,
    )
    .with_read_ceiling(1 << 20)
    .expect("the ceiling of the located read");

    let mut session = store
        .open_read(&digest, ReadRequest::default())
        .await
        .expect("the read opens where the journal says");
    let mut served = Vec::new();
    while let Some(chunk) = session.next_chunk().await.expect("the chunk comes out") {
        served.extend_from_slice(&chunk);
    }
    assert_eq!(served, content, "the session serves the whole content");
    assert_eq!(
        destination.the_verifies(),
        0,
        "the proof asked the store for its own verdict instead of reading the bytes"
    );
    assert_eq!(
        destination.the_materialized(),
        0,
        "the proof materialized the object: {} bytes came to memory",
        destination.the_materialized()
    );
}

// ---------------------------------------------------------------------------
// The located read of a migrated content: ONE download, and a ceiling that
// is a capacity verdict and never a corruption.
//
// The content of the laboratory is VIRTUAL: a logical size that nobody ever
// holds in memory. The source serves it in bounded blocks and COUNTS what
// the read asks of it -- the GETs (the sessions opened over it) and the
// bytes it handed out -- so the test can say how many downloads one read
// cost, and whether the bytes that were served are the ones the digest
// names.

// The block the virtual content is made of: ONE block lives in memory, the
// content itself never does.
const THE_VIRTUAL_BLOCK_BYTES: u64 = 64 * 1024;

// The logical size of the migrated content: one MiB above the old ceiling
// of the proof (256 MiB). A healthy content of that size must still be
// servable, and it must be servable with ONE download.
const THE_MIGRATED_SIZE: u64 = 257 * 1024 * 1024;

// The small route of the strict reader: at or under it the verified bytes
// stay in memory, above it they are staged in the private spool.
const THE_SMALL_ROUTE_BYTES: u64 = 1024 * 1024;

// The pattern of the virtual content: a deterministic block.
fn the_virtual_block() -> bytes::Bytes {
    let block: Vec<u8> = (0..THE_VIRTUAL_BLOCK_BYTES as usize)
        .map(|index| (index as u8).wrapping_mul(31).wrapping_add(7))
        .collect();
    bytes::Bytes::from(block)
}

// The digest of a virtual content of `size` bytes: the block, repeated,
// hashed without the content ever existing whole.
fn the_virtual_digest(size: u64) -> ContentDigest {
    use sha2::{Digest, Sha256};
    let block = the_virtual_block();
    let mut hasher = Sha256::new();
    for _ in 0..size / THE_VIRTUAL_BLOCK_BYTES {
        hasher.update(&block[..]);
    }
    let mut hex = String::with_capacity(64);
    for byte in hasher.finalize() {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    ContentDigest::sha256(hex)
}

// The private place of the verified spool: inside the target's temporary
// directory, so the staging of a big content lands on a real disk and
// never on the memory of the machine.
fn the_spool_place() -> TempDir {
    TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).expect("the private spool place")
}

// The session of the virtual source: it serves the pattern in bounded
// blocks and counts the bytes it handed out.
struct VirtualSession {
    info: ReadSessionInfo,
    position: u64,
    served: Arc<AtomicU64>,
    /// Whether the session stalls on its first chunk: the mid-transfer
    /// break, made observable.
    stalls: bool,
}

#[async_trait]
impl BlobReadSession for VirtualSession {
    fn the_info(&self) -> &ReadSessionInfo {
        &self.info
    }

    async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>, BlobError> {
        if self.stalls {
            // The source that never answers: the read waits on it until
            // it is cancelled.
            std::future::pending::<()>().await;
        }
        if self.position >= self.info.length {
            return Ok(None);
        }
        let wanted = THE_VIRTUAL_BLOCK_BYTES.min(self.info.length - self.position) as usize;
        let block = the_virtual_block();
        let start = ((self.info.offset + self.position) % THE_VIRTUAL_BLOCK_BYTES) as usize;
        let wanted = wanted.min(block.len() - start);
        let chunk = block.slice(start..start + wanted);
        self.position += wanted as u64;
        self.served.fetch_add(wanted as u64, Ordering::SeqCst);
        Ok(Some(chunk))
    }

    fn bytes_read(&self) -> u64 {
        self.position
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        Ok(())
    }
}

// A source whose content is VIRTUAL: a logical size that is never
// materialized, served in bounded blocks, counting the GETs (the sessions
// opened over it) and the bytes it handed out.
struct VirtualStore {
    size: u64,
    /// Whether this source holds the content at all.
    holds: bool,
    /// Whether the session stalls on its first chunk.
    stalls: bool,
    /// The GETs: the sessions opened over this source.
    gets: AtomicU64,
    /// The bytes this source handed out.
    served: Arc<AtomicU64>,
    sidecars: Mutex<HashMap<String, Vec<u8>>>,
}

impl VirtualStore {
    /// The source that holds nothing at all.
    fn absent() -> Arc<Self> {
        Arc::new(Self {
            size: 0,
            holds: false,
            stalls: false,
            gets: AtomicU64::new(0),
            served: Arc::new(AtomicU64::new(0)),
            sidecars: Mutex::new(HashMap::new()),
        })
    }

    /// The source that holds a virtual content of `size` bytes.
    fn holding(size: u64) -> Arc<Self> {
        Arc::new(Self {
            size,
            holds: true,
            stalls: false,
            gets: AtomicU64::new(0),
            served: Arc::new(AtomicU64::new(0)),
            sidecars: Mutex::new(HashMap::new()),
        })
    }

    /// The source that holds a virtual content and never answers.
    fn stalling(size: u64) -> Arc<Self> {
        Arc::new(Self {
            size,
            holds: true,
            stalls: true,
            gets: AtomicU64::new(0),
            served: Arc::new(AtomicU64::new(0)),
            sidecars: Mutex::new(HashMap::new()),
        })
    }

    /// The GETs: the sessions this source was asked for.
    fn the_gets(&self) -> u64 {
        self.gets.load(Ordering::SeqCst)
    }

    /// The bytes this source handed out.
    fn the_served(&self) -> u64 {
        self.served.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl BlobStore for VirtualStore {
    async fn put(&self, _bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        Err(BlobError::Unavailable(
            "this source is virtual: it stores nothing".to_owned(),
        ))
    }

    async fn get(&self, _digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        Err(BlobError::Unavailable(
            "this source is virtual: it never materializes a whole content".to_owned(),
        ))
    }

    async fn exists(&self, _digest: &ContentDigest) -> Result<bool, BlobError> {
        Ok(self.holds)
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        Err(BlobError::Unavailable(
            "this source is virtual: it accepts no write".to_owned(),
        ))
    }

    async fn get_with(
        &self,
        _digest: &ContentDigest,
        _policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        Err(BlobError::Unavailable(
            "this source is virtual: it never materializes a whole content".to_owned(),
        ))
    }

    async fn length(&self, _digest: &ContentDigest) -> Result<u64, BlobError> {
        if self.holds {
            Ok(self.size)
        } else {
            Err(BlobError::NotFound)
        }
    }

    async fn read_range(
        &self,
        _digest: &ContentDigest,
        _offset: u64,
        _length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        Err(BlobError::Unavailable(
            "this source is virtual: it never materializes a whole content".to_owned(),
        ))
    }

    async fn verify(&self, _digest: &ContentDigest) -> Result<(), BlobError> {
        Err(BlobError::Unavailable(
            "this source is virtual: it takes no generic verdict".to_owned(),
        ))
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        if !self.holds {
            return Err(BlobError::NotFound);
        }
        // Whole reads deliberately expose their declared length so the
        // located reader's own reconciliation remains under test.
        if request.range.is_some()
            && let Some(expected) = request.expected_length
            && expected != self.size
        {
            return Err(BlobError::LengthMismatch {
                expected,
                found: self.size,
            });
        }
        let (offset, length) = request
            .range
            .map_or((0, self.size), |range| (range.offset, range.length));
        if offset.checked_add(length).is_none_or(|end| end > self.size) {
            return Err(BlobError::LengthMismatch {
                expected: length,
                found: self.size.saturating_sub(offset),
            });
        }
        self.gets.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(VirtualSession {
            info: ReadSessionInfo {
                digest: digest.clone(),
                total_length: self.size,
                offset,
                length,
            },
            position: 0,
            served: Arc::clone(&self.served),
            stalls: self.stalls,
        }))
    }

    async fn put_sidecar(&self, name: &str, bytes: &[u8]) -> Result<(), BlobError> {
        self.sidecars
            .lock()
            .unwrap()
            .insert(name.to_owned(), bytes.to_vec());
        Ok(())
    }

    async fn get_sidecar(&self, name: &str) -> Result<Option<Vec<u8>>, BlobError> {
        Ok(self.sidecars.lock().unwrap().get(name).cloned())
    }
}

struct ComposedRead {
    cache: Arc<hodei_hub::hot_cache::HotBlobCache>,
    origin: Arc<VirtualStore>,
    destination: Arc<VirtualStore>,
    journal: Arc<MemoryJournal>,
    root: TempDir,
    digest: ContentDigest,
    size: u64,
}

impl ComposedRead {
    fn new() -> Self {
        let size = THE_VIRTUAL_BLOCK_BYTES * 8;
        let digest = the_virtual_digest(size);
        let origin = VirtualStore::absent();
        let destination = VirtualStore::holding(size);
        let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
        journal.place_at(&digest, Phase::Retired);
        let located = Arc::new(LocatedStore::new(
            origin.clone(),
            destination.clone(),
            journal.clone(),
        ));
        let root = the_spool_place();
        let cache = Arc::new(
            hodei_hub::hot_cache::HotBlobCache::open(
                located,
                hodei_hub::hot_cache::HotCacheConfig::over(root.path().join("cache")),
            )
            .expect("the cache opens"),
        );
        Self {
            cache,
            origin,
            destination,
            journal,
            root,
            digest,
            size,
        }
    }
}

#[tokio::test]
async fn composed_cold_and_warm_reads_preserve_one_proof_and_lease() {
    for small_limit in [THE_VIRTUAL_BLOCK_BYTES * 8, 1024] {
        let fixture = ComposedRead::new();
        let (budget, gate) = TheCountingGate::new();
        let reader = VerifiedReader::strict(
            fixture.cache.clone(),
            Some(gate),
            fixture.root.path(),
            small_limit,
        );
        for attempt in 1..=2 {
            let content = reader
                .the_whole(&fixture.digest, Some(fixture.size))
                .await
                .unwrap();
            assert_eq!(
                content
                    .the_interval(0, THE_VIRTUAL_BLOCK_BYTES)
                    .await
                    .unwrap(),
                the_virtual_block()
            );
            assert_eq!(
                fixture.destination.the_gets(),
                1,
                "warm read must use the cache"
            );
            assert_eq!(fixture.destination.the_served(), fixture.size);
            assert_eq!(fixture.origin.the_gets(), 0);
            // HSP-506: expectations in bytes, not lease counts. The
            // returned content owns exactly one live reservation
            // naming the content bytes; the transport reservation
            // (spool route) died at the handover and every promotion
            // slice died with its write.
            assert_eq!(budget.the_live(), 1, "the returned content owns the lease");
            if small_limit >= fixture.size {
                assert_eq!(budget.the_buffer_live_bytes(), fixture.size);
                assert_eq!(budget.the_spool_live_bytes(), 0);
                assert_eq!(budget.the_spools(), 0);
                assert_eq!(budget.the_spooled_bytes(), 0);
                assert_eq!(
                    budget.the_peak_buffer_live_bytes(),
                    fixture.size + hodei_hub::blob::READ_CHUNK_BYTES as u64,
                    "the buffered lease plus one covered promotion slice"
                );
            } else {
                assert_eq!(
                    budget.the_buffer_live_bytes(),
                    0,
                    "the transport reservation died at the handover"
                );
                assert_eq!(budget.the_spool_live_bytes(), fixture.size);
                assert_eq!(budget.the_spooled_bytes(), fixture.size * attempt);
                assert_eq!(
                    budget.the_peak_buffer_live_bytes(),
                    hodei_hub::blob::READ_CHUNK_CEILING_BYTES as u64,
                    "transport reserved at the ceiling during verification"
                );
            }
            drop(content);
            assert_eq!(budget.the_live(), 0);
        }
        assert_eq!(fixture.cache.the_entries(), (1, fixture.size));
        assert!(fixture.cache.the_cache_is_clean());
    }
}

#[tokio::test]
async fn composed_manifest_window_is_pinned_and_costs_only_its_blocks() {
    use hodei_hub::integrity_manifest::{InMemoryManifestAuthority, seal_registered};
    use hodei_hub::verified_manifest::VerifiedManifestSource;
    let fixture = ComposedRead::new();
    let authority = InMemoryManifestAuthority::default();
    seal_registered(
        &*fixture.destination,
        &authority,
        &fixture.digest,
        fixture.size,
        1024,
    )
    .await
    .unwrap();
    let before_bytes = fixture.destination.the_served();
    let before_gets = fixture.destination.the_gets();
    let source = VerifiedManifestSource::open(
        fixture.cache.clone(),
        &authority,
        &fixture.digest,
        fixture.size,
    )
    .await
    .unwrap();
    let offset = 777;
    let length = 4096;
    let mut window = source.the_window(offset, length).await.unwrap();
    // The window hands out chunks as `Bytes`; the served body is accumulated
    // in an owned buffer so later chunks can be appended to the first one.
    let mut served: Vec<u8> = window.the_next_chunk().await.unwrap().unwrap().to_vec();
    fixture.journal.place_at(&fixture.digest, Phase::Origin);
    while let Some(chunk) = window.the_next_chunk().await.unwrap() {
        served.extend_from_slice(&chunk);
    }
    assert_eq!(
        served,
        the_virtual_block().slice(offset as usize..(offset + length) as usize)
    );
    assert_eq!(fixture.destination.the_gets() - before_gets, 1);
    assert_eq!(fixture.destination.the_served() - before_bytes, 5120);
    assert!(fixture.destination.the_served() - before_bytes <= length + 2 * 1024);
    assert_eq!(fixture.origin.the_gets(), 0);
    assert_eq!(
        fixture.cache.the_entries(),
        (0, 0),
        "fragments are never admitted"
    );
    assert!(fixture.cache.the_cache_is_clean());
    println!(
        "window_bytes=5120 window_sessions=1 window_length=4096 block_size=1024 spool_bytes=0"
    );
}

#[tokio::test]
async fn composed_manifest_refuses_corrupt_cached_block_and_tampered_evidence() {
    use hodei_hub::integrity_manifest::{
        InMemoryManifestAuthority, IntegrityManifestError, seal_registered,
        the_manifest_sidecar_name,
    };
    use hodei_hub::verified_manifest::VerifiedManifestSource;
    let fixture = ComposedRead::new();
    let authority = InMemoryManifestAuthority::default();
    seal_registered(
        &*fixture.destination,
        &authority,
        &fixture.digest,
        fixture.size,
        1024,
    )
    .await
    .unwrap();
    let reader = VerifiedReader::strict(fixture.cache.clone(), None, fixture.root.path(), 1024);
    drop(
        reader
            .the_whole(&fixture.digest, Some(fixture.size))
            .await
            .unwrap(),
    );
    let before = fixture.destination.the_served();
    let source = VerifiedManifestSource::open(
        fixture.cache.clone(),
        &authority,
        &fixture.digest,
        fixture.size,
    )
    .await
    .unwrap();
    let value = &fixture.digest.value;
    let entry = fixture
        .root
        .path()
        .join("cache")
        .join(&value[..2])
        .join(&value[2..4])
        .join(value);
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = std::fs::OpenOptions::new().write(true).open(entry).unwrap();
        file.seek(SeekFrom::Start(1024)).unwrap();
        file.write_all(&[0]).unwrap();
    }
    let mut window = source.the_window(1024, 1024).await.unwrap();
    assert!(matches!(
        window.the_next_chunk().await,
        Err(IntegrityManifestError::BlockCorrupted { index: 1 })
    ));
    assert!(window.the_next_chunk().await.unwrap().is_none());
    assert_eq!(
        fixture.destination.the_served(),
        before,
        "a corrupt pinned source never switches"
    );
    let sidecar = the_manifest_sidecar_name(&fixture.digest);
    fixture
        .destination
        .put_sidecar(&sidecar, b"tampered")
        .await
        .unwrap();
    assert!(matches!(
        VerifiedManifestSource::open(
            fixture.cache.clone(),
            &authority,
            &fixture.digest,
            fixture.size
        )
        .await,
        Err(IntegrityManifestError::Unauthenticated { .. })
    ));
    assert_eq!(fixture.destination.the_served(), before);
}

#[tokio::test]
async fn composed_cache_hit_retains_the_located_read_ceiling() {
    let ComposedRead {
        cache,
        origin,
        destination,
        journal,
        root,
        digest,
        size,
    } = ComposedRead::new();
    let reader = VerifiedReader::strict(cache.clone(), None, root.path(), 1024);
    drop(reader.the_whole(&digest, Some(size)).await.unwrap());
    drop(reader);
    drop(cache);
    let located = LocatedStore::new(origin, destination.clone(), journal)
        .with_read_ceiling(size - 1)
        .unwrap();
    let cache = Arc::new(
        hodei_hub::hot_cache::HotBlobCache::open(
            Arc::new(located),
            hodei_hub::hot_cache::HotCacheConfig::over(root.path().join("cache")),
        )
        .unwrap(),
    );
    let (budget, gate) = TheCountingGate::new();
    let reader = VerifiedReader::strict(cache.clone(), Some(gate), root.path(), 1024);
    assert!(matches!(
        reader.the_whole(&digest, Some(size)).await,
        Err(VerifiedReadError::SpoolExceeds)
    ));
    assert_eq!(destination.the_gets(), 1);
    assert_eq!(budget.the_spools() + budget.the_buffers(), 0);
    assert!(matches!(
        cache
            .open_manifest_read(&digest, ReadRequest::the_range(0, 1024))
            .await,
        Err(BlobError::Unavailable(_))
    ));
}

#[tokio::test]
async fn composed_cold_corruption_is_never_admitted_and_returns_the_lease() {
    let fixture = ComposedRead::new();
    let digest = ContentDigest::of_bytes(b"not the content the destination serves");
    fixture.journal.place_at(&digest, Phase::Retired);
    let (budget, gate) = TheCountingGate::new();
    let reader =
        VerifiedReader::strict(fixture.cache.clone(), Some(gate), fixture.root.path(), 1024);
    assert!(matches!(
        reader.the_whole(&digest, Some(fixture.size)).await,
        Err(VerifiedReadError::Store(BlobError::Corrupted { .. }))
    ));
    assert_eq!(budget.the_live(), 0);
    // HSP-506, in bytes: the spool reservation and the transport
    // reservation (one ceiling) coexisted during verification, and
    // both came back with the refusal.
    assert_eq!(budget.the_peak(), 2);
    assert_eq!(
        budget.the_peak_buffer_live_bytes(),
        hodei_hub::blob::READ_CHUNK_CEILING_BYTES as u64
    );
    assert_eq!(budget.the_buffer_live_bytes(), 0);
    assert_eq!(budget.the_spool_live_bytes(), 0);
    assert_eq!(fixture.cache.the_entries(), (0, 0));
    assert!(fixture.cache.the_cache_is_clean());
}

#[tokio::test]
async fn composed_missing_location_keeps_an_explicit_failure_without_reservation_leak() {
    let fixture = ComposedRead::new();
    fixture.journal.place_at(&fixture.digest, Phase::Origin);
    let (budget, gate) = TheCountingGate::new();
    let reader =
        VerifiedReader::strict(fixture.cache.clone(), Some(gate), fixture.root.path(), 1024);
    assert!(matches!(
        reader.the_whole(&fixture.digest, Some(fixture.size)).await,
        Err(VerifiedReadError::Store(BlobError::NotFound))
    ));
    assert_eq!(budget.the_live(), 0);
    assert_eq!(fixture.destination.the_gets(), 0);
    assert_eq!(fixture.cache.the_entries(), (0, 0));
}

// A migrated content above the OLD ceiling of the proof is still served,
// and it is served with ONE download: the verification and the serving
// share the same pass over the source, and the bytes that leave are the
// ones the digest names.
//
// The old ceiling was the ceiling of the PROOF (256 MiB) and it was not
// wired to the deployment: a healthy content above it stopped being
// served at all. The ceiling that bounds a located read now belongs to
// the read, and the read above it is a capacity verdict, not a
// corruption and not an absence.
#[tokio::test]
async fn a_migrated_content_above_the_old_ceiling_is_served_with_one_download() {
    let digest = the_virtual_digest(THE_MIGRATED_SIZE);
    let origin = VirtualStore::absent();
    let destination = VirtualStore::holding(THE_MIGRATED_SIZE);
    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    journal.place_at(&digest, Phase::Retired);
    let store = LocatedStore::new(
        origin.clone() as Arc<dyn BlobStore>,
        destination.clone() as Arc<dyn BlobStore>,
        journal.clone() as Arc<dyn LocationJournal>,
    );
    let spool = the_spool_place();
    let reader = VerifiedReader::strict(Arc::new(store), None, spool.path(), THE_SMALL_ROUTE_BYTES);

    let content = reader
        .the_whole(&digest, Some(THE_MIGRATED_SIZE))
        .await
        .expect("the migrated content is served");

    assert_eq!(
        content.the_length(),
        THE_MIGRATED_SIZE,
        "the served content is the whole of it"
    );
    assert_eq!(
        destination.the_gets(),
        1,
        "the source was asked once: the verification and the serving share the same pass"
    );
    assert_eq!(
        destination.the_served(),
        THE_MIGRATED_SIZE,
        "the source was read once, not twice"
    );
    assert_eq!(
        origin.the_gets(),
        0,
        "the origin was never asked: the destination proved itself"
    );
    let block = the_virtual_block();
    let window = content
        .the_interval(0, THE_VIRTUAL_BLOCK_BYTES)
        .await
        .expect("the window of the verified content");
    assert_eq!(
        window.as_slice(),
        &block[..],
        "the bytes that leave are the ones the digest names"
    );
}

// The ceiling of the located read is a CAPACITY verdict: the content above
// it is refused before a single byte is read, and the refusal is neither
// a corruption nor an absence.
#[tokio::test]
async fn a_content_above_the_configured_ceiling_is_a_capacity_refusal() {
    let digest = the_virtual_digest(THE_MIGRATED_SIZE);
    let origin = VirtualStore::absent();
    let destination = VirtualStore::holding(THE_MIGRATED_SIZE);
    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    journal.place_at(&digest, Phase::Retired);
    let store = LocatedStore::new(
        origin.clone() as Arc<dyn BlobStore>,
        destination.clone() as Arc<dyn BlobStore>,
        journal.clone() as Arc<dyn LocationJournal>,
    )
    .with_read_ceiling(THE_SMALL_ROUTE_BYTES)
    .expect("the ceiling of the located read");
    let spool = the_spool_place();
    let reader = VerifiedReader::strict(Arc::new(store), None, spool.path(), THE_SMALL_ROUTE_BYTES);

    let error = reader
        .the_whole(&digest, Some(THE_MIGRATED_SIZE))
        .await
        .expect_err("the ceiling of the read refuses the content");

    assert!(
        matches!(error, VerifiedReadError::SpoolExceeds),
        "the refusal is a capacity verdict, not a corruption and not an absence: {error}"
    );
    assert_eq!(
        destination.the_served(),
        0,
        "the refusal is taken before a byte is read"
    );
    assert_eq!(
        origin.the_gets(),
        0,
        "the origin was never asked: the content is the same everywhere it is placed"
    );
}

// A destination that does not hold the bytes is a verdict about the
// CONTENT: the read falls back to the origin before a byte is served, and
// the bytes that leave are the origin's.
#[tokio::test]
async fn a_destination_that_does_not_hold_the_bytes_falls_back_before_any_byte() {
    let digest = the_virtual_digest(THE_MIGRATED_SIZE);
    let origin = VirtualStore::holding(THE_MIGRATED_SIZE);
    let destination = VirtualStore::holding(THE_VIRTUAL_BLOCK_BYTES * 2);
    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    journal.place_at(&digest, Phase::Switched);
    let store = LocatedStore::new(
        origin.clone() as Arc<dyn BlobStore>,
        destination.clone() as Arc<dyn BlobStore>,
        journal.clone() as Arc<dyn LocationJournal>,
    );
    let spool = the_spool_place();
    let reader = VerifiedReader::strict(Arc::new(store), None, spool.path(), THE_SMALL_ROUTE_BYTES);

    let content = reader
        .the_whole(&digest, Some(THE_MIGRATED_SIZE))
        .await
        .expect("the read falls back to the origin");

    assert_eq!(
        destination.the_gets(),
        1,
        "the destination was asked once, and it did not prove itself"
    );
    assert_eq!(
        origin.the_gets(),
        1,
        "the origin was asked once, after the destination failed to prove itself"
    );
    let block = the_virtual_block();
    let window = content
        .the_interval(0, THE_VIRTUAL_BLOCK_BYTES)
        .await
        .expect("the window of the verified content");
    assert_eq!(
        window.as_slice(),
        &block[..],
        "the bytes that leave are the origin's, the ones the digest names"
    );
}

// A journal that cannot be read keeps the ORIGIN first: the fallback of a
// failed journal is the origin and then the destination, and the two are
// never mixed in one answer.
#[tokio::test]
async fn a_journal_that_cannot_be_read_keeps_the_origin_first() {
    let digest = the_virtual_digest(THE_MIGRATED_SIZE);
    let origin = VirtualStore::holding(THE_MIGRATED_SIZE);
    let destination = VirtualStore::holding(THE_MIGRATED_SIZE);
    // The journal is never plugged in: every ask of it fails, and the
    // read falls back to the origin and then to the destination.
    let journal = Arc::new(hodei_artifacts_api::recovery::DeferredJournal::default());
    let store = LocatedStore::new(
        origin.clone() as Arc<dyn BlobStore>,
        destination.clone() as Arc<dyn BlobStore>,
        journal as Arc<dyn LocationJournal>,
    );
    let spool = the_spool_place();
    let reader = VerifiedReader::strict(Arc::new(store), None, spool.path(), THE_SMALL_ROUTE_BYTES);

    let content = reader
        .the_whole(&digest, Some(THE_MIGRATED_SIZE))
        .await
        .expect("the read falls back to the origin");

    assert_eq!(
        origin.the_gets(),
        1,
        "the origin is the first candidate when the journal cannot be read"
    );
    assert_eq!(
        destination.the_gets(),
        0,
        "the destination was never asked: the origin answered"
    );
    assert_eq!(content.the_length(), THE_MIGRATED_SIZE);
}

// A cancelled read never falls back to the other source: the cancellation
// is the end of the read, not a verdict about the content of the source.
#[tokio::test]
async fn a_cancelled_read_never_falls_back_to_the_other_source() {
    let digest = the_virtual_digest(THE_MIGRATED_SIZE);
    let origin = VirtualStore::holding(THE_MIGRATED_SIZE);
    let destination = VirtualStore::stalling(THE_MIGRATED_SIZE);
    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    journal.place_at(&digest, Phase::Switched);
    let store = Arc::new(LocatedStore::new(
        origin.clone() as Arc<dyn BlobStore>,
        destination.clone() as Arc<dyn BlobStore>,
        journal.clone() as Arc<dyn LocationJournal>,
    )) as Arc<dyn BlobStore>;
    let spool = the_spool_place();
    let reader = VerifiedReader::strict(store, None, spool.path(), THE_SMALL_ROUTE_BYTES);

    let read =
        tokio::spawn(async move { reader.the_whole(&digest, Some(THE_MIGRATED_SIZE)).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while destination.the_gets() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the destination was asked");
    read.abort();
    assert!(
        read.await
            .expect_err("the read was cancelled")
            .is_cancelled(),
        "the read ended by cancellation"
    );
    assert_eq!(
        origin.the_gets(),
        0,
        "the cancellation never asked the other source"
    );
}

// The interval of a migrated content is carved from WHAT WAS VERIFIED: the
// source is asked once, and the bytes of the window are the ones the
// digest names.
#[tokio::test]
async fn an_interval_of_a_migrated_content_is_carved_from_what_was_verified() {
    let digest = the_virtual_digest(THE_MIGRATED_SIZE);
    let origin = VirtualStore::absent();
    let destination = VirtualStore::holding(THE_MIGRATED_SIZE);
    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    journal.place_at(&digest, Phase::Retired);
    let store = LocatedStore::new(
        origin.clone() as Arc<dyn BlobStore>,
        destination.clone() as Arc<dyn BlobStore>,
        journal.clone() as Arc<dyn LocationJournal>,
    );
    let spool = the_spool_place();
    let reader = VerifiedReader::strict(Arc::new(store), None, spool.path(), THE_SMALL_ROUTE_BYTES);

    let offset = THE_VIRTUAL_BLOCK_BYTES * 3;
    let content = reader
        .the_range(
            &digest,
            Some(THE_MIGRATED_SIZE),
            offset,
            THE_VIRTUAL_BLOCK_BYTES,
        )
        .await
        .expect("the window is verified");
    let window = content
        .the_interval(offset, THE_VIRTUAL_BLOCK_BYTES)
        .await
        .expect("the window of the verified content");

    let block = the_virtual_block();
    assert_eq!(
        window.as_slice(),
        &block[..],
        "the window is the pattern the digest names"
    );
    assert_eq!(
        destination.the_gets(),
        1,
        "the window cost one GET to the source: it was carved from what was verified"
    );
    assert_eq!(
        destination.the_served(),
        THE_MIGRATED_SIZE,
        "the source was read once, not twice"
    );
}

// ---------------------------------------------------------------------------
// The budget of the located read: ONE reservation, the RAM pool only for the
// small route, and a cancellation that gives the budget back.
//
// The gate below COUNTS the reservations of the data plane: how many are
// live at once (the peak), how many were drawn from the RAM pool and how
// many from the disk, and how many bytes each of them named. The counters
// are the evidence of the budget, and they are deterministic: a read that
// draws two reservations at once is a double reservation, and a read that
// draws the RAM pool for a content that never fits in it is a read that
// breaks the memory ceiling.

// The counters of the data plane.
#[derive(Debug, Default)]
struct TheBudget {
    /// The reservations that are alive right now.
    live: AtomicU64,
    /// The most reservations that were alive at once.
    peak: AtomicU64,
    /// The reservations drawn from the RAM pool.
    buffers: AtomicU64,
    /// The reservations drawn from the disk.
    spools: AtomicU64,
    /// The bytes the RAM pool lent.
    buffered_bytes: AtomicU64,
    /// The bytes the disk lent.
    spooled_bytes: AtomicU64,
    /// The RAM bytes alive right now (HSP-506: lease expectations are
    /// quantities in bytes, not counts of leases).
    buffer_live_bytes: AtomicU64,
    /// The disk bytes alive right now.
    spool_live_bytes: AtomicU64,
    /// The most RAM bytes alive at once.
    peak_buffer_live_bytes: AtomicU64,
}

impl TheBudget {
    fn the_live(&self) -> u64 {
        self.live.load(Ordering::SeqCst)
    }

    fn the_peak(&self) -> u64 {
        self.peak.load(Ordering::SeqCst)
    }

    fn the_buffers(&self) -> u64 {
        self.buffers.load(Ordering::SeqCst)
    }

    fn the_spools(&self) -> u64 {
        self.spools.load(Ordering::SeqCst)
    }

    fn the_buffered_bytes(&self) -> u64 {
        self.buffered_bytes.load(Ordering::SeqCst)
    }

    fn the_spooled_bytes(&self) -> u64 {
        self.spooled_bytes.load(Ordering::SeqCst)
    }

    fn the_buffer_live_bytes(&self) -> u64 {
        self.buffer_live_bytes.load(Ordering::SeqCst)
    }

    fn the_spool_live_bytes(&self) -> u64 {
        self.spool_live_bytes.load(Ordering::SeqCst)
    }

    fn the_peak_buffer_live_bytes(&self) -> u64 {
        self.peak_buffer_live_bytes.load(Ordering::SeqCst)
    }
}

// The gate of the data plane: it counts what it lends and takes the bytes
// back when the reservation dies.
struct TheCountingGate {
    budget: Arc<TheBudget>,
}

impl TheCountingGate {
    fn new() -> (Arc<TheBudget>, Arc<Self>) {
        let budget = Arc::new(TheBudget::default());
        (
            Arc::clone(&budget),
            Arc::new(Self {
                budget: Arc::clone(&budget),
            }),
        )
    }

    /// A reservation is taken and the peak is measured.
    fn the_reservation(&self) {
        let live = self.budget.live.fetch_add(1, Ordering::SeqCst) + 1;
        let mut peak = self.budget.peak.load(Ordering::SeqCst);
        while live > peak {
            match self
                .budget
                .peak
                .compare_exchange(peak, live, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => break,
                Err(seen) => peak = seen,
            }
        }
    }
}

// The lease of one reservation: it gives the bytes back when it dies, and
// it dies with the LAST holder of it -- the content, or a write that was
// still landing on the disk.
#[derive(Debug)]
struct TheCountingLease {
    budget: Arc<TheBudget>,
    bytes: u64,
    buffer: bool,
}

impl Drop for TheCountingLease {
    fn drop(&mut self) {
        self.budget.live.fetch_sub(1, Ordering::SeqCst);
        if self.buffer {
            self.budget
                .buffer_live_bytes
                .fetch_sub(self.bytes, Ordering::SeqCst);
        } else {
            self.budget
                .spool_live_bytes
                .fetch_sub(self.bytes, Ordering::SeqCst);
        }
    }
}

impl hodei_hub::verified_read::VerifiedLease for TheCountingLease {}

#[async_trait]
impl hodei_hub::verified_read::VerifiedReadGate for TheCountingGate {
    async fn acquire_buffer(
        &self,
        bytes: u64,
    ) -> Result<
        Box<dyn hodei_hub::verified_read::VerifiedLease>,
        hodei_hub::verified_read::SpoolRefusal,
    > {
        self.the_reservation();
        self.budget.buffers.fetch_add(1, Ordering::SeqCst);
        self.budget
            .buffered_bytes
            .fetch_add(bytes, Ordering::SeqCst);
        let live = self
            .budget
            .buffer_live_bytes
            .fetch_add(bytes, Ordering::SeqCst)
            + bytes;
        let mut peak = self.budget.peak_buffer_live_bytes.load(Ordering::SeqCst);
        while live > peak {
            match self.budget.peak_buffer_live_bytes.compare_exchange(
                peak,
                live,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(seen) => peak = seen,
            }
        }
        Ok(Box::new(TheCountingLease {
            budget: Arc::clone(&self.budget),
            bytes,
            buffer: true,
        }))
    }

    async fn acquire_spool(
        &self,
        bytes: u64,
    ) -> Result<
        Box<dyn hodei_hub::verified_read::VerifiedLease>,
        hodei_hub::verified_read::SpoolRefusal,
    > {
        self.the_reservation();
        self.budget.spools.fetch_add(1, Ordering::SeqCst);
        self.budget.spooled_bytes.fetch_add(bytes, Ordering::SeqCst);
        self.budget
            .spool_live_bytes
            .fetch_add(bytes, Ordering::SeqCst);
        Ok(Box::new(TheCountingLease {
            budget: Arc::clone(&self.budget),
            bytes,
            buffer: false,
        }))
    }
}

// A migrated content above the old ceiling is served with ONE spool
// reservation naming the content bytes, plus one transport reservation
// naming the transport ceiling during verification only (HSP-506): the
// content is staged on the disk, so the memory a read holds does not
// grow with the size of the content.
//
// The counters are the evidence, in bytes: the spool reservation names
// exactly the bytes the content weighs, once. A read that staged the
// content twice -- once to prove it and once more to serve it -- would
// name the content bytes twice.
#[tokio::test]
async fn a_migrated_read_draws_one_reservation_and_never_the_ram_pool() {
    let digest = the_virtual_digest(THE_MIGRATED_SIZE);
    let origin = VirtualStore::absent();
    let destination = VirtualStore::holding(THE_MIGRATED_SIZE);
    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    journal.place_at(&digest, Phase::Retired);
    let store = LocatedStore::new(
        origin.clone() as Arc<dyn BlobStore>,
        destination.clone() as Arc<dyn BlobStore>,
        journal.clone() as Arc<dyn LocationJournal>,
    );
    let spool = the_spool_place();
    let (budget, gate) = TheCountingGate::new();
    let reader = VerifiedReader::strict(
        Arc::new(store),
        Some(gate as Arc<dyn hodei_hub::verified_read::VerifiedReadGate>),
        spool.path(),
        THE_SMALL_ROUTE_BYTES,
    );

    let content = reader
        .the_whole(&digest, Some(THE_MIGRATED_SIZE))
        .await
        .expect("the migrated content is served");

    assert_eq!(
        budget.the_spools(),
        1,
        "the content was staged once: the verification and the serving share the same pass"
    );
    // HSP-506, in bytes: the spool reservation (disk) names the
    // content once; the transport reservation names the transport
    // ceiling once, only during verification, and dies at the
    // handover. The RAM pool never holds the content itself.
    assert_eq!(
        budget.the_buffers(),
        1,
        "one transport reservation during verification"
    );
    assert_eq!(
        budget.the_buffered_bytes(),
        hodei_hub::blob::READ_CHUNK_CEILING_BYTES as u64,
        "the transport reservation names the ceiling, in bytes"
    );
    assert_eq!(
        budget.the_buffer_live_bytes(),
        0,
        "the transport reservation died at the handover"
    );
    assert_eq!(
        budget.the_peak_buffer_live_bytes(),
        hodei_hub::blob::READ_CHUNK_CEILING_BYTES as u64
    );
    assert_eq!(
        budget.the_peak(),
        2,
        "spool and transport reservations coexisted only during verification"
    );
    assert_eq!(
        budget.the_spooled_bytes(),
        THE_MIGRATED_SIZE,
        "the reservation names the bytes of the content, once"
    );
    assert_eq!(
        budget.the_spool_live_bytes(),
        THE_MIGRATED_SIZE,
        "the spool reservation lives with the verified content"
    );
    assert_eq!(
        budget.the_live(),
        1,
        "the reservation lives with the verified content"
    );
    drop(content);
    assert_eq!(
        budget.the_live(),
        0,
        "the reservation dies with the content that holds it"
    );
}

// A content that fits the small route is served from the RAM pool, and the
// disk is never asked for it: the memory ceiling is the one that decides
// which route a read takes, and each route draws from its own pool.
#[tokio::test]
async fn a_small_content_draws_the_ram_pool_and_not_the_disk() {
    let size = THE_VIRTUAL_BLOCK_BYTES * 2;
    let digest = the_virtual_digest(size);
    let origin = VirtualStore::absent();
    let destination = VirtualStore::holding(size);
    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    journal.place_at(&digest, Phase::Retired);
    let store = LocatedStore::new(
        origin.clone() as Arc<dyn BlobStore>,
        destination.clone() as Arc<dyn BlobStore>,
        journal.clone() as Arc<dyn LocationJournal>,
    );
    let spool = the_spool_place();
    let (budget, gate) = TheCountingGate::new();
    let reader = VerifiedReader::strict(
        Arc::new(store),
        Some(gate as Arc<dyn hodei_hub::verified_read::VerifiedReadGate>),
        spool.path(),
        THE_SMALL_ROUTE_BYTES,
    );

    let content = reader
        .the_whole(&digest, Some(size))
        .await
        .expect("the small content is served");

    assert_eq!(
        budget.the_buffers(),
        1,
        "the small route draws the RAM pool once"
    );
    assert_eq!(
        budget.the_spools(),
        0,
        "the small route never stages the content on the disk"
    );
    assert_eq!(
        budget.the_buffered_bytes(),
        size,
        "the reservation of the RAM pool names the bytes of the content"
    );
    assert_eq!(budget.the_peak(), 1, "one reservation at a time");
    drop(content);
    assert_eq!(
        budget.the_live(),
        0,
        "the reservation dies with the content"
    );
}

// A cancelled read gives the budget back and never asks the other source:
// the cancellation is the end of the read, not a verdict about the content
// of the source.
#[tokio::test]
async fn a_cancelled_read_gives_the_budget_back_and_asks_nobody_else() {
    let digest = the_virtual_digest(THE_MIGRATED_SIZE);
    let origin = VirtualStore::holding(THE_MIGRATED_SIZE);
    let destination = VirtualStore::stalling(THE_MIGRATED_SIZE);
    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    journal.place_at(&digest, Phase::Switched);
    let store = Arc::new(LocatedStore::new(
        origin.clone() as Arc<dyn BlobStore>,
        destination.clone() as Arc<dyn BlobStore>,
        journal.clone() as Arc<dyn LocationJournal>,
    )) as Arc<dyn BlobStore>;
    let spool = the_spool_place();
    let (budget, gate) = TheCountingGate::new();
    let reader = VerifiedReader::strict(
        store,
        Some(gate as Arc<dyn hodei_hub::verified_read::VerifiedReadGate>),
        spool.path(),
        THE_SMALL_ROUTE_BYTES,
    );

    let read =
        tokio::spawn(async move { reader.the_whole(&digest, Some(THE_MIGRATED_SIZE)).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while destination.the_gets() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the destination was asked");
    read.abort();
    assert!(
        read.await
            .expect_err("the read was cancelled")
            .is_cancelled(),
        "the read ended by cancellation"
    );
    assert_eq!(
        origin.the_gets(),
        0,
        "the cancellation never asked the other source"
    );
    // The reservation of the cancelled read is given back: the budget is
    // not held by a read that no longer exists.
    tokio::time::timeout(Duration::from_secs(5), async {
        while budget.the_live() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the budget of the cancelled read came back");
    // HSP-506, in bytes: at the stall the spool reservation and the
    // transport reservation (one ceiling) coexisted, and both came
    // back with the cancellation asserted above.
    assert_eq!(budget.the_peak(), 2);
    assert_eq!(
        budget.the_buffered_bytes(),
        hodei_hub::blob::READ_CHUNK_CEILING_BYTES as u64,
        "the transport reservation named the ceiling, in bytes"
    );
    assert_eq!(budget.the_buffer_live_bytes(), 0);
    assert_eq!(budget.the_spool_live_bytes(), 0);
}

// A source that declares ANOTHER length is a verdict about the content,
// and it is never a downgrade: a source that holds a fragment of the
// content is not served as if it held the whole.
#[tokio::test]
async fn a_source_that_declares_another_length_never_downgrades_the_content() {
    // The destination holds a healthy content of 128 KiB, and the digest
    // names exactly that content: it would prove itself if nobody
    // compared the length it declares with the one the read declared.
    let size = THE_VIRTUAL_BLOCK_BYTES * 2;
    let digest = the_virtual_digest(size);
    let origin = VirtualStore::absent();
    let destination = VirtualStore::holding(size);
    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    journal.place_at(&digest, Phase::Switched);
    let store = LocatedStore::new(
        origin.clone() as Arc<dyn BlobStore>,
        destination.clone() as Arc<dyn BlobStore>,
        journal.clone() as Arc<dyn LocationJournal>,
    );
    let spool = the_spool_place();
    let reader = VerifiedReader::strict(Arc::new(store), None, spool.path(), THE_SMALL_ROUTE_BYTES);

    // The read declares the length of a bigger content: the destination
    // does not hold it, and the read must say so instead of serving the
    // fragment it does hold.
    let error = reader
        .the_whole(&digest, Some(THE_MIGRATED_SIZE))
        .await
        .expect_err("the fragment is not the content");

    assert!(
        matches!(
            error,
            VerifiedReadError::Store(BlobError::LengthMismatch { .. })
        ),
        "the refusal names the contradiction of the lengths: {error}"
    );
}

// The gate that lends nothing: every reservation is refused, and the
// refusal is the budget's own verdict.
struct TheRefusingGate;

#[async_trait]
impl hodei_hub::verified_read::VerifiedReadGate for TheRefusingGate {
    async fn acquire_buffer(
        &self,
        _bytes: u64,
    ) -> Result<
        Box<dyn hodei_hub::verified_read::VerifiedLease>,
        hodei_hub::verified_read::SpoolRefusal,
    > {
        Err(hodei_hub::verified_read::SpoolRefusal::Saturated {
            retry_after_secs: Some(1),
        })
    }

    async fn acquire_spool(
        &self,
        _bytes: u64,
    ) -> Result<
        Box<dyn hodei_hub::verified_read::VerifiedLease>,
        hodei_hub::verified_read::SpoolRefusal,
    > {
        Err(hodei_hub::verified_read::SpoolRefusal::Saturated {
            retry_after_secs: Some(1),
        })
    }
}

// A budget that cannot lend the bytes refuses the located read WITHOUT
// asking the source for anything: the reservation is drawn before the
// candidate is opened, so a saturated budget costs no download at all.
//
// The order is the contract: a read that opens the session first and
// reserves afterwards pays for the whole content before the budget can
// say no.
#[tokio::test]
async fn a_saturated_budget_refuses_the_located_read_without_asking_the_source() {
    let digest = the_virtual_digest(THE_MIGRATED_SIZE);
    let origin = VirtualStore::absent();
    let destination = VirtualStore::holding(THE_MIGRATED_SIZE);
    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    journal.place_at(&digest, Phase::Retired);
    let store = LocatedStore::new(
        origin.clone() as Arc<dyn BlobStore>,
        destination.clone() as Arc<dyn BlobStore>,
        journal.clone() as Arc<dyn LocationJournal>,
    );
    let spool = the_spool_place();
    let reader = VerifiedReader::strict(
        Arc::new(store),
        Some(Arc::new(TheRefusingGate)),
        spool.path(),
        THE_SMALL_ROUTE_BYTES,
    );

    let error = reader
        .the_whole(&digest, Some(THE_MIGRATED_SIZE))
        .await
        .expect_err("the saturated budget refuses the read");

    assert!(
        matches!(
            error,
            VerifiedReadError::SpoolSaturated {
                retry_after_secs: Some(1)
            }
        ),
        "the refusal is the budget's own verdict: {error}"
    );
    assert_eq!(
        destination.the_gets(),
        0,
        "the source was never asked: the reservation is drawn before the open"
    );
    assert_eq!(
        destination.the_served(),
        0,
        "not one byte was read: the refusal costs no download"
    );
    assert_eq!(origin.the_gets(), 0, "the origin was never asked either");
}

// ---------------------------------------------------------------------------
// HSP-502 (AUD16-09): the whole-content manifest download must share the
// pinned authenticated opening of the range route. Its counters are the
// evidence: sessions opened over the source and bytes the source handed
// out, cold and warm, at a placed (retired) and a single (origin) location.
// No benchmark is claimed: the counters are exact counts of the cheap
// composed case above (eight 64 KiB virtual blocks, evidence block of
// 1024 bytes).

/// The expected bytes of the composed virtual content: the pattern block
/// repeated to the fixture size.
fn the_composed_expected(size: u64) -> Vec<u8> {
    let block = the_virtual_block();
    let mut expected = Vec::with_capacity(size as usize);
    while (expected.len() as u64) < size {
        expected.extend_from_slice(&block);
    }
    expected.truncate(size as usize);
    expected
}

/// Seals and registers the evidence of the composed fixture over its
/// destination, exactly as the window cases do.
async fn seal_the_composed_destination(
    fixture: &ComposedRead,
) -> hodei_hub::integrity_manifest::InMemoryManifestAuthority {
    use hodei_hub::integrity_manifest::{InMemoryManifestAuthority, seal_registered};
    let authority = InMemoryManifestAuthority::default();
    seal_registered(
        &*fixture.destination,
        &authority,
        &fixture.digest,
        fixture.size,
        1024,
    )
    .await
    .unwrap();
    authority
}

/// Cold cache, placed digest (retired: destination first, origin second):
/// the whole download by manifest reads the source ONCE -- one session,
/// `size` bytes -- and admits the verified whole content, while the
/// range route already cost one session over its touched blocks.
#[tokio::test]
async fn composed_manifest_whole_cold_retired_reads_the_source_once() {
    use hodei_hub::integrity_manifest::InMemoryManifestAuthority;
    use hodei_hub::verified_manifest::VerifiedManifestSource;

    let fixture = ComposedRead::new();
    let authority: InMemoryManifestAuthority = seal_the_composed_destination(&fixture).await;
    let source = VerifiedManifestSource::open(
        fixture.cache.clone(),
        &authority,
        &fixture.digest,
        fixture.size,
    )
    .await
    .unwrap();
    assert_eq!(fixture.cache.the_entries(), (0, 0), "the cache starts cold");
    let gets_before = fixture.destination.the_gets();
    let served_before = fixture.destination.the_served();

    let mut stream = source.the_whole().await.expect("the whole content opens");
    let mut served: Vec<u8> = Vec::new();
    // Pinning is part of the contract: switching the journal after the
    // open cannot move a live stream to the other location.
    let mut journal_switched = false;
    while let Some(block) = stream.the_next_block().await.expect("each block checks") {
        if !journal_switched {
            fixture.journal.place_at(&fixture.digest, Phase::Origin);
            journal_switched = true;
        }
        served.extend_from_slice(&block);
    }

    let sessions = fixture.destination.the_gets() - gets_before;
    let bytes = fixture.destination.the_served() - served_before;
    println!(
        "AUD16-09 cold_retired_whole sessions={sessions} served={bytes} size={} origin_gets={}",
        fixture.size,
        fixture.origin.the_gets()
    );
    assert_eq!(served, the_composed_expected(fixture.size));
    assert_eq!(
        sessions, 1,
        "the whole download opened the source once: no whole-object proof before serving"
    );
    assert_eq!(
        bytes, fixture.size,
        "the source handed out the content once, not once to prove it and once to serve it"
    );
    assert_eq!(fixture.origin.the_gets(), 0, "the origin was never asked");
    assert_eq!(
        fixture.cache.the_entries(),
        (1, fixture.size),
        "a complete whole download still admits the verified content"
    );
    assert!(fixture.cache.the_cache_is_clean());
}

/// Cold cache, single location (origin phase): the whole download by
/// manifest also reads the source once. This is the counterpoint of the
/// placed case: with one candidate there was never a proof to skip, and
/// the shared opening must not invent a second read either.
#[tokio::test]
async fn composed_manifest_whole_cold_origin_reads_the_source_once() {
    use hodei_hub::hot_cache::HotBlobCache;
    use hodei_hub::integrity_manifest::{InMemoryManifestAuthority, seal_registered};
    use hodei_hub::verified_manifest::VerifiedManifestSource;

    let size = THE_VIRTUAL_BLOCK_BYTES * 8;
    let digest = the_virtual_digest(size);
    let origin = VirtualStore::holding(size);
    let destination = VirtualStore::absent();
    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    journal.place_at(&digest, Phase::Origin);
    let located = Arc::new(LocatedStore::new(
        origin.clone(),
        destination.clone(),
        journal.clone(),
    ));
    let root = the_spool_place();
    let cache = Arc::new(
        HotBlobCache::open(
            located,
            hodei_hub::hot_cache::HotCacheConfig::over(root.path().join("cache")),
        )
        .expect("the cache opens"),
    );
    let authority = InMemoryManifestAuthority::default();
    seal_registered(&*origin, &authority, &digest, size, 1024)
        .await
        .unwrap();
    let source =
        VerifiedManifestSource::open(cache.clone(), &authority, &digest, size)
            .await
            .unwrap();
    let gets_before = origin.the_gets();
    let served_before = origin.the_served();

    let mut stream = source.the_whole().await.expect("the whole content opens");
    let mut served: Vec<u8> = Vec::new();
    while let Some(block) = stream.the_next_block().await.expect("each block checks") {
        served.extend_from_slice(&block);
    }

    let sessions = origin.the_gets() - gets_before;
    let bytes = origin.the_served() - served_before;
    println!(
        "AUD16-09 cold_origin_whole sessions={sessions} served={bytes} size={size} destination_gets={}",
        destination.the_gets()
    );
    assert_eq!(served, the_composed_expected(size));
    assert_eq!(sessions, 1, "the source was opened once");
    assert_eq!(bytes, size, "the source handed out the content once");
    assert_eq!(destination.the_gets(), 0, "the destination was never asked");
    assert_eq!(cache.the_entries(), (1, size), "the whole download admits");
}

/// Warm cache: a corrupt LATER block of the cached copy is discovered at
/// its block, never before the first byte. The whole download delivers
/// the blocks that check and refuses at the corrupt one without handing
/// out its bytes; the source counters stay at zero because the copy is
/// local. The verdict invalidates the entry: the NEXT request
/// repopulates it from the healthy source with one session, and a
/// healthy hit after that reads nothing from the source again.
#[tokio::test]
async fn composed_manifest_whole_warm_delivers_blocks_before_a_later_corruption() {
    use hodei_hub::integrity_manifest::InMemoryManifestAuthority;
    use hodei_hub::verified_manifest::VerifiedManifestSource;

    let fixture = ComposedRead::new();
    let authority: InMemoryManifestAuthority = seal_the_composed_destination(&fixture).await;
    // Warm the cache through the strict route, then snapshot the source.
    let reader = VerifiedReader::strict(fixture.cache.clone(), None, fixture.root.path(), 1024);
    drop(
        reader
            .the_whole(&fixture.digest, Some(fixture.size))
            .await
            .unwrap(),
    );
    drop(reader);
    assert_eq!(fixture.cache.the_entries(), (1, fixture.size));
    let gets_before = fixture.destination.the_gets();
    let served_before = fixture.destination.the_served();

    // Corrupt one byte inside block 2 (evidence block: 1024 bytes).
    let value = &fixture.digest.value;
    let entry = fixture
        .root
        .path()
        .join("cache")
        .join(&value[..2])
        .join(&value[2..4])
        .join(value);
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = std::fs::OpenOptions::new().write(true).open(entry).unwrap();
        file.seek(SeekFrom::Start(2048)).unwrap();
        file.write_all(&[0]).unwrap();
    }

    let source = VerifiedManifestSource::open(
        fixture.cache.clone(),
        &authority,
        &fixture.digest,
        fixture.size,
    )
    .await
    .unwrap();
    let opened = source.the_whole().await;
    let mut delivered: u64 = 0;
    let verdict = match &opened {
        Ok(_) => "opened",
        Err(error) => {
            println!("AUD16-09 warm_whole open_refused={error:?}");
            "refused_at_open"
        }
    };
    assert_eq!(
        verdict, "opened",
        "the warm whole download opens without proving the cached copy whole"
    );
    let mut stream = opened.expect("the warm whole content opens");
    let mut failure = None;
    let mut handed_out: Vec<u8> = Vec::new();
    while let Some(block) = match stream.the_next_block().await {
        Ok(block) => block,
        Err(error) => {
            failure = Some(error);
            None
        }
    } {
        delivered += block.len() as u64;
        handed_out.extend_from_slice(&block);
    }
    let sessions = fixture.destination.the_gets() - gets_before;
    let bytes = fixture.destination.the_served() - served_before;
    println!(
        "AUD16-09 warm_whole sessions={sessions} served={bytes} delivered_before_refusal={delivered}"
    );
    assert_eq!(
        failure,
        Some(hodei_hub::integrity_manifest::IntegrityManifestError::BlockCorrupted { index: 2 }),
        "the refusal names the corrupt block, at its block"
    );
    assert_eq!(
        delivered, 2048,
        "the two blocks that check were delivered before the corrupt one"
    );
    assert_eq!(
        handed_out,
        the_composed_expected(fixture.size)[..2048],
        "no byte of the corrupt block was ever handed out"
    );
    assert_eq!(sessions, 0, "a warm read never asks the source");
    assert_eq!(bytes, 0, "a warm read hands out no source bytes");
    assert!(stream.the_next_block().await.unwrap().is_none());
    drop(stream);
    assert_eq!(
        fixture.cache.the_entries(),
        (0, 0),
        "the corruption verdict invalidated the cached copy for future requests"
    );

    // Second request: the entry is gone, so the download repopulates
    // it from the healthy source -- one session, the content once --
    // and serves the full verified content.
    let gets_before = fixture.destination.the_gets();
    let served_before = fixture.destination.the_served();
    let origin_before = fixture.origin.the_gets();
    let source = VerifiedManifestSource::open(
        fixture.cache.clone(),
        &authority,
        &fixture.digest,
        fixture.size,
    )
    .await
    .unwrap();
    let mut stream = source.the_whole().await.expect("the second whole opens");
    assert_eq!(
        stream.origin_tracker().origin(),
        hodei_hub::blob::ReadOrigin::Underlying,
        "the second request is served by the source, not by the corrupt copy"
    );
    let mut served: Vec<u8> = Vec::new();
    while let Some(block) = stream.the_next_block().await.expect("each block checks") {
        served.extend_from_slice(&block);
    }
    drop(stream);
    let sessions = fixture.destination.the_gets() - gets_before;
    let bytes = fixture.destination.the_served() - served_before;
    println!(
        "AUD16-09 warm_whole_second sessions={sessions} served={bytes} size={} origin_delta={} entries={:?}",
        fixture.size,
        fixture.origin.the_gets() - origin_before,
        fixture.cache.the_entries()
    );
    assert_eq!(served, the_composed_expected(fixture.size));
    assert_eq!(
        sessions, 1,
        "the repopulation opened the healthy source once"
    );
    assert_eq!(
        bytes, fixture.size,
        "the repopulation handed out the content once"
    );
    assert_eq!(
        fixture.origin.the_gets() - origin_before,
        0,
        "the destination answered; the origin was never asked"
    );
    assert_eq!(
        fixture.cache.the_entries(),
        (1, fixture.size),
        "the second request repopulated a valid entry"
    );
    assert!(fixture.cache.the_cache_is_clean());

    // Healthy hit after the repopulation: served locally, with no
    // source session and no whole-object proof before serving.
    let gets_before = fixture.destination.the_gets();
    let served_before = fixture.destination.the_served();
    let source = VerifiedManifestSource::open(
        fixture.cache.clone(),
        &authority,
        &fixture.digest,
        fixture.size,
    )
    .await
    .unwrap();
    let mut stream = source.the_whole().await.expect("the healthy hit opens");
    assert_eq!(
        stream.origin_tracker().origin(),
        hodei_hub::blob::ReadOrigin::HotCache,
        "the healthy hit is served by the repopulated local copy"
    );
    let first = stream
        .the_next_block()
        .await
        .expect("the first block checks")
        .expect("the content has a first block");
    assert_eq!(first.len(), 1024);
    let mut served: Vec<u8> = Vec::new();
    served.append(&mut first.to_vec());
    while let Some(block) = stream.the_next_block().await.expect("each block checks") {
        served.extend_from_slice(&block);
    }
    drop(stream);
    let sessions = fixture.destination.the_gets() - gets_before;
    let bytes = fixture.destination.the_served() - served_before;
    println!(
        "AUD16-09 warm_whole_third sessions={sessions} served={bytes} delivered={}",
        served.len()
    );
    assert_eq!(served, the_composed_expected(fixture.size));
    assert_eq!(
        sessions, 0,
        "a healthy hit re-reads nothing from the source"
    );
    assert_eq!(bytes, 0, "a healthy hit hands out no source bytes");
    assert_eq!(fixture.cache.the_entries(), (1, fixture.size));
}

/// The located read ceiling is respected identically by the whole and
/// the range manifest downloads, warm and cold: above the ceiling both
/// refuse as a capacity verdict before a byte of the source is served,
/// exactly as the range route already did.
#[tokio::test]
async fn composed_manifest_whole_and_window_respect_the_located_ceiling() {
    use hodei_hub::integrity_manifest::{InMemoryManifestAuthority, IntegrityManifestError};
    use hodei_hub::verified_manifest::VerifiedManifestSource;

    // Warm first under the default ceiling, then reopen the same cache
    // directory over a located store whose ceiling is one byte short,
    // as in `composed_cache_hit_retains_the_located_read_ceiling`.
    let fixture = ComposedRead::new();
    let authority: InMemoryManifestAuthority = seal_the_composed_destination(&fixture).await;
    let reader = VerifiedReader::strict(fixture.cache.clone(), None, fixture.root.path(), 1024);
    drop(
        reader
            .the_whole(&fixture.digest, Some(fixture.size))
            .await
            .unwrap(),
    );
    drop(reader);
    // Release the first cache (and its directory lock) so the same cache
    // directory can be reopened over the ceilinged located store.
    drop(fixture.cache);
    let located = LocatedStore::new(
        fixture.origin.clone(),
        fixture.destination.clone(),
        fixture.journal.clone(),
    )
    .with_read_ceiling(fixture.size - 1)
    .unwrap();
    let warm_cache = Arc::new(
        hodei_hub::hot_cache::HotBlobCache::open(
            Arc::new(located),
            hodei_hub::hot_cache::HotCacheConfig::over(fixture.root.path().join("cache")),
        )
        .unwrap(),
    );
    let source = VerifiedManifestSource::open(
        warm_cache.clone(),
        &authority,
        &fixture.digest,
        fixture.size,
    )
    .await
    .unwrap();
    let served_before = fixture.destination.the_served();
    let whole = source.the_whole().await;
    let whole_served = fixture.destination.the_served() - served_before;
    println!(
        "AUD16-09 warm_ceiling whole={:?} destination_served_delta={whole_served}",
        whole.as_ref().map(|_| "opened").unwrap_or("refused")
    );
    assert!(
        matches!(whole, Err(IntegrityManifestError::Store(BlobError::Unavailable(_)))),
        "the warm whole download refuses above the located ceiling like the range does"
    );
    assert_eq!(whole_served, 0, "no source byte was served above the ceiling");

    let window = source.the_window(0, 1024).await;
    assert!(
        matches!(window, Err(IntegrityManifestError::Store(BlobError::Unavailable(_)))),
        "the warm window refuses above the located ceiling"
    );

    // Cold: a fresh cache over the same ceiling. The refusal still costs
    // no served byte -- the session may be opened to learn its length,
    // but nothing is handed out for a content above the ceiling.
    let cold_root = the_spool_place();
    let cold_located = LocatedStore::new(
        fixture.origin.clone(),
        fixture.destination.clone(),
        fixture.journal.clone(),
    )
    .with_read_ceiling(fixture.size - 1)
    .unwrap();
    let cold_cache = Arc::new(
        hodei_hub::hot_cache::HotBlobCache::open(
            Arc::new(cold_located),
            hodei_hub::hot_cache::HotCacheConfig::over(cold_root.path().join("cache")),
        )
        .unwrap(),
    );
    let cold_source = VerifiedManifestSource::open(
        cold_cache.clone(),
        &authority,
        &fixture.digest,
        fixture.size,
    )
    .await
    .unwrap();
    let gets_before = fixture.destination.the_gets();
    let served_before = fixture.destination.the_served();
    let whole = cold_source.the_whole().await;
    let sessions = fixture.destination.the_gets() - gets_before;
    let bytes = fixture.destination.the_served() - served_before;
    println!(
        "AUD16-09 cold_ceiling_whole sessions={sessions} served={bytes} size={}",
        fixture.size
    );
    assert!(
        matches!(whole, Err(IntegrityManifestError::Store(BlobError::Unavailable(_)))),
        "the cold whole download refuses above the located ceiling"
    );
    assert_eq!(bytes, 0, "the cold whole refusal served no byte");

    let window = cold_source.the_window(0, 1024).await;
    assert!(
        matches!(window, Err(IntegrityManifestError::Store(BlobError::Unavailable(_)))),
        "the cold window refuses above the located ceiling"
    );
}
