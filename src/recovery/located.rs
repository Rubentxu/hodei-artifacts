//! The content store whose reads follow the location journal (HSP-325).
//!
//! Reads of a digest go where its journal row says (see
//! `hodei_catalog::location`):
//!
//! - no row, or phase `origin`: the origin, and only the origin;
//! - phase `switched` or `retired`: the destination first and, if it does not
//!   hold verified bytes, the origin (every store verifies the digest it
//!   returns, so a fallback can never serve other bytes);
//! - the journal cannot be read (error or timeout; bounded by a short timeout and
//!   a breaker that skips the journal for a few seconds): the origin and then the
//!   destination, for the
//!   same reason. A read never answers with unverified bytes.
//!
//! Writes always go to the origin (a new blob is born there), and the reclaim
//! and conditional views are the origin's: the garbage collection and the repair
//! keep working on the origin and are neither blocked nor redirected by the
//! journal.
//!
//! Two budgets shape a read of a placed content, and they are kept apart:
//!
//! - the **ceiling of the located read** ([`LocatedStore::with_read_ceiling`])
//!   is the capacity of the READ: a content above it is refused as a capacity
//!   limit -- the explicit negative of a read that does not fit -- before a
//!   single byte is staged, and never as a corruption and never as an
//!   absence. It is the deployment's own, and it is independent of the
//!   ceilings of the migration: a healthy copy that a migration would refuse
//!   to move is still content this deployment may serve.
//! - the **budget of the data plane** is the memory and the disk the
//!   verification spends while it authenticates the content.
//!
//! The strict serving path goes through
//! [`VerifiedContentSource`]: the located store authenticates the candidate
//! that holds the content in ONE pass, under ONE reservation and in ONE
//! private spool, and hands the verified content over ready to serve. The
//! verification and the serving therefore share the same work: the source is
//! read once, not once to prove it and once more to serve it.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use hodei_catalog::{CatalogError, LocationEntry, LocationJournal, LocationLease, Phase};
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{BlobReadSession, BlobWriteSession, ReadPolicy, ReadRequest};
use hodei_hub::reclaim::{BlobReclaim, ConditionalBlob};
use hodei_hub::verified_read::{
    TheReservation, VerifiedContent, VerifiedContentSource, VerifiedReadError, VerifiedRoute,
};
use hodei_hub::{BlobError, BlobStore};

use super::transfer;

/// How long a read waits for the journal by default.
pub const DEFAULT_JOURNAL_TIMEOUT: Duration = Duration::from_secs(1);

/// How long reads skip the journal after it failed or timed out, by default.
pub const DEFAULT_JOURNAL_COOLDOWN: Duration = Duration::from_secs(5);

/// The most bytes a located read may serve, by default.
///
/// The ceiling belongs to the READ, not to the migration: a deployment
/// that migrates blobs of up to 256 MiB can still serve content bigger
/// than that, and the ceiling that says so is the one the deployment
/// declares for the read (`content.located_read_max_bytes`). The default
/// is 1 GiB -- the size of the biggest request the data plane admits --
/// and it is INDEPENDENT of the migration ceilings: a read is not a
/// migration, and a healthy copy that a migration would refuse to move is
/// still content the platform can serve.
pub const DEFAULT_LOCATED_READ_MAX_BYTES: u64 = 1024 * 1024 * 1024;

/// The accepted range of the journal timeout.
pub const JOURNAL_TIMEOUT_RANGE: std::ops::RangeInclusive<Duration> =
    Duration::from_millis(100)..=Duration::from_secs(10);

/// The accepted range of the breaker cooldown.
pub const JOURNAL_COOLDOWN_RANGE: std::ops::RangeInclusive<Duration> =
    Duration::from_secs(1)..=Duration::from_secs(60);

/// A journal that is plugged in after the store that needs it is built (the
/// catalog that holds the journal is opened with a probe over this very store).
/// Until it is plugged in every call fails, and the reads fall back to the
/// origin and then the destination.
#[derive(Default)]
pub struct DeferredJournal {
    inner: std::sync::OnceLock<Arc<dyn LocationJournal>>,
}

impl DeferredJournal {
    /// Plugs the real journal in (the first call wins).
    pub fn plug(&self, journal: Arc<dyn LocationJournal>) {
        let _ = self.inner.set(journal);
    }

    fn journal(&self) -> Result<&Arc<dyn LocationJournal>, CatalogError> {
        self.inner
            .get()
            .ok_or_else(|| CatalogError::unavailable("the location journal is not plugged in"))
    }
}

#[async_trait]
impl LocationJournal for DeferredJournal {
    async fn location_of(
        &self,
        digest: &ContentDigest,
    ) -> Result<Option<LocationEntry>, CatalogError> {
        self.journal()?.location_of(digest).await
    }

    async fn acquire_location(
        &self,
        digest: &ContentDigest,
        owner: &str,
        lease_for: Duration,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<LocationLease, CatalogError> {
        self.journal()?
            .acquire_location(digest, owner, lease_for, now)
            .await
    }

    async fn advance_location(
        &self,
        lease: &LocationLease,
        from: Phase,
        to: Phase,
    ) -> Result<LocationEntry, CatalogError> {
        self.journal()?.advance_location(lease, from, to).await
    }

    async fn release_location(&self, lease: &LocationLease) -> Result<(), CatalogError> {
        self.journal()?.release_location(lease).await
    }

    async fn digest_owners(
        &self,
        digest: &ContentDigest,
    ) -> Result<Vec<(String, String)>, CatalogError> {
        self.journal()?.digest_owners(digest).await
    }

    async fn destination_of(&self) -> Result<Option<String>, CatalogError> {
        self.journal()?.destination_of().await
    }

    async fn bind_destination(
        &self,
        expected: Option<&str>,
        identity: &str,
    ) -> Result<(), CatalogError> {
        self.journal()?.bind_destination(expected, identity).await
    }

    async fn has_live_placements(&self) -> Result<bool, CatalogError> {
        self.journal()?.has_live_placements().await
    }
}

/// Why a boot refuses to serve with the destination its configuration names.
///
/// The journal's placed rows (phase `switched` or `retired`) belong to one
/// destination: the one they were written for. A boot whose declared
/// destination is not provably that one must not serve those rows as if the
/// declared one held the bytes -- the reads would be reinterpreted onto a
/// store that was never written, turning placed blobs invisible or
/// advancing the phases of a place that never wrote them. The refusal names
/// the reason and keeps the origin exactly as it is.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlacementRefusal {
    /// The journal carries placed rows no boot ever attributed to a
    /// destination: which store they point to cannot be proven, so none may
    /// be declared over them.
    #[error(
        "the location journal holds placed rows written before any destination was recorded, \
         so no destination can be declared over them: keep serving without one (the origin \
         stays exactly as it is) or declare again the destination those rows were written \
         for once it can be proven"
    )]
    Unidentified,
    /// The journal's placed rows were written for another destination.
    #[error(
        "the location journal holds placed rows written for the destination '{bound}', not \
         for the declared '{declared}': declaring another destination would reinterpret \
         those rows onto a store that never received them, so the boot refuses and the \
         origin stays exactly as it is -- declare '{bound}' again, or empty its rows \
         (rollback each placement) before naming another destination"
    )]
    Mismatched {
        /// The destination the rows were written for.
        bound: String,
        /// The destination this boot declared.
        declared: String,
    },
    /// The journal cannot prove which destination its rows belong to (it does
    /// not record one, or the record cannot be read): the boot does not guess.
    #[error(
        "the location journal cannot prove which destination its placed rows were written \
         for ({detail}), and a boot with a declared destination does not guess: the origin \
         stays exactly as it is"
    )]
    Unprovable {
        /// What the journal answered.
        detail: String,
    },
    /// The binding moved while the verdict was being applied: another boot
    /// changed it in between, and this boot's verdict is stale.
    #[error(
        "the destination binding of the location journal moved while this boot was \
         deciding: {detail}"
    )]
    Raced {
        /// What the bind answered.
        detail: String,
    },
}

/// Decides whether a boot with `declared` as its destination may serve the
/// journal's placed rows, and binds the journal when the decision allows it.
///
/// - a journal bound to exactly `declared` serves: the rows belong to the
///   destination this boot names;
/// - a journal bound elsewhere with placed rows refuses: serving would
///   reinterpret them ([`PlacementRefusal::Mismatched`]);
/// - a journal bound elsewhere with NO placed rows re-binds: nothing is left
///   to reinterpret, the change of destination is safe;
/// - an unbound journal with placed rows refuses: the rows predate the
///   record, nobody can prove which store they point at
///   ([`PlacementRefusal::Unidentified`]);
/// - an unbound journal without placed rows binds for the first time.
///
/// A journal that does not record the destination at all refuses too: the
/// default answers of the trait are errors, and the boot does not guess.
pub async fn the_placement_gate(
    journal: &dyn LocationJournal,
    declared: &str,
) -> Result<(), PlacementRefusal> {
    let bound = journal
        .destination_of()
        .await
        .map_err(|error| PlacementRefusal::Unprovable {
            detail: error.to_string(),
        })?;
    let live =
        journal
            .has_live_placements()
            .await
            .map_err(|error| PlacementRefusal::Unprovable {
                detail: error.to_string(),
            })?;
    match bound.as_deref() {
        Some(bound) if bound == declared => Ok(()),
        Some(bound) => {
            if live {
                Err(PlacementRefusal::Mismatched {
                    bound: bound.to_string(),
                    declared: declared.to_string(),
                })
            } else {
                journal
                    .bind_destination(Some(bound), declared)
                    .await
                    .map_err(|error| PlacementRefusal::Raced {
                        detail: error.to_string(),
                    })
            }
        }
        None => {
            if live {
                Err(PlacementRefusal::Unidentified)
            } else {
                journal
                    .bind_destination(None, declared)
                    .await
                    .map_err(|error| PlacementRefusal::Raced {
                        detail: error.to_string(),
                    })
            }
        }
    }
}

/// A content store that reads where the journal says.
///
/// The store holds two candidates -- the origin and the migration
/// destination -- and the journal says which one a read may use first. The
/// ceiling of the located read bounds what a read of this store may serve.
pub struct LocatedStore {
    origin: Arc<dyn BlobStore>,
    destination: Arc<dyn BlobStore>,
    journal: Arc<dyn LocationJournal>,
    journal_timeout: Duration,
    cooldown: Duration,
    /// The ceiling of the bytes a located read may serve.
    read_ceiling: u64,
    /// While set and in the future, reads do not ask the journal (a breaker: a
    /// hung journal costs one timeout per cooldown, not one per read).
    open_until: std::sync::Mutex<Option<std::time::Instant>>,
}

impl LocatedStore {
    /// A store over `origin` and `destination`, following `journal`.
    pub fn new(
        origin: Arc<dyn BlobStore>,
        destination: Arc<dyn BlobStore>,
        journal: Arc<dyn LocationJournal>,
    ) -> Self {
        Self {
            origin,
            destination,
            journal,
            journal_timeout: DEFAULT_JOURNAL_TIMEOUT,
            cooldown: DEFAULT_JOURNAL_COOLDOWN,
            read_ceiling: DEFAULT_LOCATED_READ_MAX_BYTES,
            open_until: std::sync::Mutex::new(None),
        }
    }

    /// The same store with another ceiling for the located read.
    ///
    /// The ceiling is the capacity of the READ: a content above it is
    /// refused as a capacity limit -- never as a corruption and never as
    /// an absence -- before a single byte is staged. A ceiling of zero
    /// is refused, never clamped silently.
    pub fn with_read_ceiling(mut self, max_bytes: u64) -> Result<Self, &'static str> {
        if max_bytes == 0 {
            return Err("the ceiling of the located read must be greater than zero");
        }
        self.read_ceiling = max_bytes;
        Ok(self)
    }

    /// The same store with another journal timeout and breaker cooldown. Values
    /// outside [`JOURNAL_TIMEOUT_RANGE`] / [`JOURNAL_COOLDOWN_RANGE`] are
    /// refused, never clamped silently.
    pub fn with_journal_limits(
        mut self,
        timeout: Duration,
        cooldown: Duration,
    ) -> Result<Self, &'static str> {
        if !JOURNAL_TIMEOUT_RANGE.contains(&timeout) {
            return Err("the journal timeout must be between 100 ms and 10 s");
        }
        if !JOURNAL_COOLDOWN_RANGE.contains(&cooldown) {
            return Err("the journal cooldown must be between 1 s and 60 s");
        }
        self.journal_timeout = timeout;
        self.cooldown = cooldown;
        Ok(self)
    }

    fn breaker_open(&self) -> bool {
        self.open_until
            .lock()
            .map(|until| until.is_some_and(|at| std::time::Instant::now() < at))
            .unwrap_or(true)
    }

    fn trip(&self) {
        if let Ok(mut until) = self.open_until.lock() {
            *until = Some(std::time::Instant::now() + self.cooldown);
        }
    }

    /// The reservation of a candidate's content: the reserved buffer of
    /// the small route, the private spool of the large one.
    ///
    /// The reservation is drawn from the gate of the route -- the joint
    /// budget of the data plane -- and it is drawn BEFORE the candidate
    /// is asked for a byte, so a budget that cannot lend the bytes
    /// refuses without paying for a download.
    async fn the_reservation(
        &self,
        declared: u64,
        route: &VerifiedRoute,
    ) -> Result<TheReservation, VerifiedReadError> {
        if declared <= route.small_limit {
            TheReservation::of_the_buffer(declared, route).await
        } else {
            TheReservation::of_the_spool(declared, route).await
        }
    }

    /// The stores a read of `digest` may use, first choice first.
    async fn order(&self, digest: &ContentDigest) -> Vec<&Arc<dyn BlobStore>> {
        if self.breaker_open() {
            return vec![&self.origin, &self.destination];
        }
        match tokio::time::timeout(self.journal_timeout, self.journal.location_of(digest)).await {
            Ok(Ok(Some(entry))) if entry.phase.reads_destination() => {
                vec![&self.destination, &self.origin]
            }
            Ok(Ok(Some(entry))) if entry.phase == Phase::Origin => vec![&self.origin],
            Ok(Ok(None)) => vec![&self.origin],
            Ok(Ok(Some(_))) => vec![&self.origin],
            Ok(Err(error)) => {
                self.trip();
                tracing::error!(%error, "the location journal could not be read");
                vec![&self.origin, &self.destination]
            }
            Err(_) => {
                self.trip();
                tracing::error!("the location journal timed out");
                vec![&self.origin, &self.destination]
            }
        }
    }
}

/// Whether the next store may be tried: the first holds nothing it can vouch for.
fn may_fall_back(error: &BlobError) -> bool {
    matches!(
        error,
        BlobError::NotFound
            | BlobError::Corrupted { .. }
            | BlobError::LengthMismatch { .. }
            | BlobError::Unavailable(_)
    )
}

/// Whether a verdict of a strict read is about the CONTENT, and another
/// candidate may be asked because of it.
///
/// A verdict about the content (absent, corrupt, a length that
/// contradicts the one it declares) is what a fallback is for. A verdict
/// about the READ -- a content above the ceiling, a saturated budget, a
/// spool that could not be written -- is the same everywhere the content
/// is placed: asking another candidate would answer the same way, and
/// would hide the reason behind a second attempt.
fn may_fall_back_verified(error: &VerifiedReadError) -> bool {
    matches!(
        error,
        VerifiedReadError::Store(
            BlobError::NotFound
                | BlobError::Corrupted { .. }
                | BlobError::LengthMismatch { .. }
                | BlobError::Unavailable(_),
        ) | VerifiedReadError::LengthContradiction { .. }
    )
}

macro_rules! first_that_answers {
    ($self:ident, $digest:expr, |$store:ident| $call:expr) => {{
        let mut first_error = None;
        let mut answer = None;
        for $store in $self.order($digest).await {
            match $call.await {
                Ok(value) => {
                    answer = Some(value);
                    break;
                }
                Err(error) => {
                    let again = may_fall_back(&error);
                    first_error.get_or_insert(error);
                    if !again {
                        break;
                    }
                }
            }
        }
        match answer {
            Some(value) => Ok(value),
            None => Err(first_error.unwrap_or(BlobError::NotFound)),
        }
    }};
}

#[async_trait]
impl VerifiedContentSource for LocatedStore {
    fn the_read_ceiling(&self) -> Option<u64> {
        Some(self.read_ceiling)
    }

    /// The whole content, proved by the candidate that holds it, and
    /// served from the private spool that proved it.
    ///
    /// The candidates are tried in the order the journal says, and each
    /// one is proved BY BYTES before it is served: a candidate that does
    /// not hash to the digest is a verdict about the content, and the
    /// next candidate is asked. Nothing is served before a proof, so a
    /// fallback never mixes sources and never serves bytes nobody
    /// proved.
    ///
    /// The copy that proves itself is staged ONCE: the reservation is
    /// drawn for its declared length, the private spool holds it, and
    /// the content is served from that spool. The read therefore costs
    /// one reservation and one copy of the content -- not two, and not
    /// a download per candidate that proved itself.
    ///
    /// The ceiling of the located read is checked BEFORE the
    /// reservation is drawn: a content above it is refused as a
    /// capacity limit, and no other candidate is asked, because the
    /// content is the same everywhere it is placed.
    ///
    /// The length the caller declared is reconciled with the length the
    /// source declares: a source that names another length is a
    /// verdict about the CONTENT and the next candidate is asked, so a
    /// fragment is never served as if it were the whole.
    async fn the_verified_content(
        &self,
        digest: &ContentDigest,
        expected_length: Option<u64>,
        route: &VerifiedRoute,
    ) -> Result<VerifiedContent, VerifiedReadError> {
        let stores = self.order(digest).await;
        // The route of THIS read: the ceiling of the located read is
        // part of it, so the verification settles the reservation and
        // the staging against the same budget. It never LOOSENS the
        // ceiling the caller declared: the read serves at most what
        // both agree on, and the tighter one wins.
        let route = VerifiedRoute {
            ceiling: Some(match route.ceiling {
                Some(declared) => declared.min(self.read_ceiling),
                None => self.read_ceiling,
            }),
            ..route.clone()
        };
        let mut first_error = None;
        for store in stores {
            // The declared length of the candidate: what the read
            // declared, or the candidate's own metadata. The
            // reservation is sized with it and drawn BEFORE the
            // candidate is asked for a single byte: a budget that
            // cannot lend the bytes refuses without paying for a
            // download.
            let declared = match expected_length {
                Some(expected) => Some(expected),
                None => match store.length(digest).await {
                    Ok(length) => Some(length),
                    Err(BlobError::NotFound) => {
                        // The candidate holds nothing: a verdict about
                        // the content, and the next candidate is asked
                        // without opening anything over it.
                        first_error.get_or_insert(VerifiedReadError::Store(BlobError::NotFound));
                        continue;
                    }
                    // The candidate does not answer its own metadata:
                    // the session will declare the length, and the
                    // reservation is drawn after the open.
                    Err(_) => None,
                },
            };
            if let Some(declared) = declared
                && declared > self.read_ceiling
            {
                // The content is above the ceiling of the located read:
                // a CAPACITY verdict about the size, never a corruption
                // and never an absence -- and no candidate is asked,
                // because the content is the same everywhere it is
                // placed.
                tracing::warn!(
                    declared,
                    ceiling = self.read_ceiling,
                    "the located read refuses a content above its ceiling"
                );
                return Err(VerifiedReadError::SpoolExceeds);
            }
            let reservation = match declared {
                Some(declared) => match self.the_reservation(declared, &route).await {
                    Ok(reservation) => Some(reservation),
                    Err(error) => {
                        // A saturated budget is a verdict about the
                        // READ, not about the content: another candidate
                        // would answer the same way.
                        return Err(error);
                    }
                },
                None => None,
            };
            let mut session = match store
                .open_read(
                    digest,
                    ReadRequest {
                        range: None,
                        expected_length,
                    },
                )
                .await
            {
                Ok(session) => session,
                Err(error) => {
                    let again = may_fall_back(&error);
                    first_error.get_or_insert(VerifiedReadError::Store(error));
                    if !again {
                        break;
                    }
                    continue;
                }
            };
            // The facts the session fixed at open are the ones the
            // reservation and the ceiling are settled against.
            let declared = session.the_info().total_length;
            if let Some(expected) = expected_length
                && declared != expected
            {
                // The source contradicts the length the read declared:
                // a verdict about the CONTENT, and never a downgrade to
                // a shorter one -- a source that holds a fragment of the
                // content must not be served as if it held the whole.
                // The next candidate may be asked; the origin is the
                // authority of what the content weighs.
                let _ = session.close().await;
                first_error.get_or_insert(VerifiedReadError::Store(BlobError::LengthMismatch {
                    expected,
                    found: declared,
                }));
                continue;
            }
            if declared > self.read_ceiling {
                // The content is above the ceiling of the located read:
                // a CAPACITY verdict about the size, never a corruption
                // and never an absence. The session is closed before the
                // refusal: a refused read leaves nothing open.
                let _ = session.close().await;
                tracing::warn!(
                    declared,
                    ceiling = self.read_ceiling,
                    "the located read refuses a content above its ceiling"
                );
                return Err(VerifiedReadError::SpoolExceeds);
            }
            let reservation = match reservation {
                Some(reservation) => reservation,
                None => match self.the_reservation(declared, &route).await {
                    Ok(reservation) => reservation,
                    Err(error) => {
                        let _ = session.close().await;
                        return Err(error);
                    }
                },
            };
            let proved = if declared <= route.small_limit {
                hodei_hub::verified_read::the_buffered_content(
                    session,
                    digest,
                    declared,
                    &route,
                    reservation,
                )
                .await
            } else {
                hodei_hub::verified_read::the_spooled_content(
                    session,
                    digest,
                    declared,
                    &route,
                    reservation,
                )
                .await
            };
            match proved {
                Ok(content) => return Ok(content),
                Err(error) => {
                    if !may_fall_back_verified(&error) {
                        // The verdict is not about the content -- a
                        // capacity limit, a saturated budget, a broken
                        // spool: another candidate would answer the
                        // same way.
                        return Err(error);
                    }
                    first_error.get_or_insert(error);
                }
            }
        }
        Err(first_error.unwrap_or(VerifiedReadError::Store(BlobError::NotFound)))
    }
}

#[async_trait]
impl BlobStore for LocatedStore {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.origin.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        first_that_answers!(self, digest, |store| store.get(digest))
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        // "Not there" in the first store is an answer only if it is the last.
        let mut first_error = None;
        let stores = self.order(digest).await;
        let last = stores.len() - 1;
        for (index, store) in stores.into_iter().enumerate() {
            match store.exists(digest).await {
                Ok(true) => return Ok(true),
                Ok(false) if index == last => return Ok(false),
                Ok(false) => {}
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        Err(first_error.unwrap_or(BlobError::NotFound))
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.origin.begin().await
    }

    async fn resume(
        &self,
        handle: &str,
        written: u64,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.origin.resume(handle, written).await
    }

    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        first_that_answers!(self, digest, |store| store.get_with(digest, policy))
    }

    async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
        first_that_answers!(self, digest, |store| store.length(digest))
    }

    async fn age(&self, digest: &ContentDigest) -> Result<Option<std::time::Duration>, BlobError> {
        first_that_answers!(self, digest, |store| store.age(digest))
    }

    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        first_that_answers!(self, digest, |store| store
            .read_range(digest, offset, length))
    }

    /// The native read session, resolved like every other read: the journal
    /// is consulted **once**, at open, and the first store whose content
    /// VERIFIES is the only source the session has.
    ///
    /// "Whose content verifies" is the promise every serving read carries (a
    /// fallback can never serve other bytes): a native session is a source of
    /// BYTES, and a store can open one over content it does not hold well --
    /// the verdicts an open takes (existence, length, bounds) hash nothing.
    /// So when there is more than one candidate (a placed digest), the FIRST
    /// candidate proves itself BY BYTES, in ONE continuous read session hashed
    /// incrementally, with a declared ceiling that applies while the bytes
    /// pass: the whole object is never collected in the process, and the
    /// proof stops at the ceiling instead of judging what is beyond it. It
    /// opens the session only when its bytes hash to the digest. A candidate
    /// that stopped holding verified bytes pushes the open to the next store,
    /// exactly the fallback the whole-object reads already have; that next
    /// store does not prove itself twice, because the read's own verdict
    /// stays the last judge of whatever it serves.
    ///
    /// A candidate that does not declare read sessions is answered by its own
    /// verdict: that is the store's contract, not ours. A candidate whose
    /// content grows past the ceiling is the ceiling's own verdict: it is not
    /// a good copy, not a damaged one, and it never opens a session.
    ///
    /// The fallback happens only here, while nothing has been emitted: an
    /// open that failed is an open that emitted nothing. Once the session
    /// comes back, its source is fixed --the session object belongs to one
    /// store-- and no read of it consults the journal again, mixes origins
    /// or concatenates sources. A session whose source dies mid-transfer
    /// fails with the source's own error; it never silently continues from
    /// the other store.
    ///
    /// The strict serving path does NOT come through here: the located
    /// store authenticates the candidate that holds the content in one
    /// pass and hands the verified content over ready to serve (see
    /// [`VerifiedContentSource`]), so the source is read once and not
    /// once to prove it and once more to serve it. What this method
    /// keeps is the native session of the store that answered, and the
    /// pinning of its source for the whole life of the session.
    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        let stores = self.order(digest).await;
        let mut first_error = None;
        // A digest without a placement has ONE candidate: the read's own
        // verdict is its proof, and no store is ever read twice for it.
        let needs_proof = stores.len() > 1;
        for (index, store) in stores.iter().enumerate() {
            if needs_proof && index == 0 {
                match transfer::verify_the_stream(store.as_ref(), digest, self.read_ceiling).await {
                    Ok(transfer::StreamVerdict::Sound) => {}
                    Ok(transfer::StreamVerdict::Corrupt { found }) => {
                        first_error.get_or_insert(BlobError::Corrupted {
                            expected: digest.clone(),
                            found,
                        });
                        continue;
                    }
                    Ok(transfer::StreamVerdict::Absent) => {
                        first_error.get_or_insert(BlobError::NotFound);
                        continue;
                    }
                    Ok(transfer::StreamVerdict::Above { max }) => {
                        // The content is above the ceiling of the read:
                        // a capacity verdict about the SIZE, never a
                        // corruption and never an absence. Another
                        // candidate is not asked: the content is the
                        // same everywhere it is placed.
                        return Err(BlobError::Unavailable(format!(
                            "the located read serves at most {max} bytes"
                        )));
                    }
                    Err(error) => {
                        first_error.get_or_insert(error);
                        continue;
                    }
                }
            }
            match store.open_read(digest, request).await {
                Ok(mut session) => {
                    // The ceiling of the located read applies to what is
                    // SERVED, not only to what is proved: a session over
                    // content above it is refused before a byte leaves.
                    if session.the_info().total_length > self.read_ceiling {
                        let _ = session.close().await;
                        return Err(BlobError::Unavailable(format!(
                            "the located read serves at most {} bytes",
                            self.read_ceiling
                        )));
                    }
                    return Ok(session);
                }
                Err(error) => {
                    let again = may_fall_back(&error);
                    first_error.get_or_insert(error);
                    if !again {
                        break;
                    }
                }
            }
        }
        Err(first_error.unwrap_or(BlobError::NotFound))
    }

    /// Pins one candidate for a manifest-authenticated range without a whole
    /// digest proof. Only failed opens may fall back; block verification and
    /// all failures after open belong to the manifest reader. The whole
    /// download shares this opening, so it pins a candidate the same way.
    async fn open_manifest_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Option<Box<dyn BlobReadSession>>, BlobError> {
        let mut first_error = None;
        for store in self.order(digest).await {
            // The candidate is asked for its manifest-aware opening
            // first: a store that pins a range without proving the
            // whole digest keeps that property through the located
            // store, instead of losing it to a whole-object proof
            // taken at the candidate's plain open. Only a store
            // without that opening is answered by its plain session.
            let opened = match store.open_manifest_read(digest, request).await {
                Ok(Some(session)) => Ok(session),
                Ok(None) => store.open_read(digest, request).await,
                Err(error) => Err(error),
            };
            match opened {
                Ok(mut session) => {
                    if session.the_info().total_length > self.read_ceiling {
                        let _ = session.close().await;
                        return Err(BlobError::Unavailable(format!(
                            "the located read serves at most {} bytes",
                            self.read_ceiling
                        )));
                    }
                    return Ok(Some(session));
                }
                Err(error) => {
                    let again = may_fall_back(&error);
                    first_error.get_or_insert(error);
                    if !again {
                        break;
                    }
                }
            }
        }
        Err(first_error.unwrap_or(BlobError::NotFound))
    }

    /// The store's own strict verification, when it has one.
    ///
    /// The located read is the one read that cannot serve a candidate
    /// without proving it: a placed digest has two possible sources,
    /// and the one that answers may not hold the bytes. The proof has
    /// to happen BEFORE a byte is served, so the content has to be
    /// staged and hashed first -- and then it must be served FROM that
    /// stage, or the read would download it twice.
    ///
    /// This is the seam that says so: the reader asks, the located
    /// store answers with the verified content, and the reservation and
    /// the private spool are drawn ONCE, for ONE copy.
    fn the_verified_source(&self) -> Option<&dyn VerifiedContentSource> {
        Some(self)
    }

    /// The store's own verdict: the contract of the stores underneath, with
    /// no promise about the bytes they consume to reach it. The read path
    /// does not lean on it: the proof of a candidate is made by bytes.
    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        first_that_answers!(self, digest, |store| store.verify(digest))
    }

    /// The evidence of a content, written where the content is written.
    ///
    /// The evidence lives next to the bytes it describes, and the bytes
    /// of this store are published to the ORIGIN: a sidecar written
    /// anywhere else would describe a copy that does not exist. The
    /// default of the trait refuses the write, and a refusal here is
    /// worse than a missing sidecar: it would retire the per-fragment
    /// route of a deployment that declared it, without a word.
    async fn put_sidecar(&self, name: &str, bytes: &[u8]) -> Result<(), BlobError> {
        self.origin.put_sidecar(name, bytes).await
    }

    /// The evidence of a content, wherever it was written.
    ///
    /// The origin is asked first -- that is where the publication wrote
    /// it -- and the destination after it, because a migration copies
    /// the BYTES of a content and not its evidence. Which copy answers
    /// does not matter: the evidence is bound to the content by the
    /// registration in the deployment's authority, and a copy that
    /// hashes to the registered digest is the same evidence.
    async fn get_sidecar(&self, name: &str) -> Result<Option<Vec<u8>>, BlobError> {
        for store in [&self.origin, &self.destination] {
            match store.get_sidecar(name).await {
                Ok(Some(bytes)) => return Ok(Some(bytes)),
                Ok(None) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    /// The evidence of a content, under the bound, wherever it was
    /// written.
    ///
    /// The bound is asked of the store that answers, so a sidecar past
    /// the bound is refused before it is collected -- the same verdict
    /// the store underneath would give.
    async fn get_sidecar_bounded(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, BlobError> {
        for store in [&self.origin, &self.destination] {
            match store.get_sidecar_bounded(name, max_bytes).await {
                Ok(Some(bytes)) => return Ok(Some(bytes)),
                Ok(None) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    fn opens_read_sessions(&self) -> bool {
        self.origin.opens_read_sessions() || self.destination.opens_read_sessions()
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        self.origin.reclaimer()
    }

    fn conditional(&self) -> Option<&dyn ConditionalBlob> {
        self.origin.conditional()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use hodei_hub::blob::{InMemoryBlobStore, ReadRange, ReadSessionInfo};

    /// The journal that answers reads from a fixed row and **counts** how
    /// many times it was asked: a read session resolved per frame would
    /// show here.
    struct CountingJournal {
        row: Mutex<Option<LocationEntry>>,
        asked: AtomicUsize,
    }

    impl CountingJournal {
        fn saying(digest: &ContentDigest, phase: Phase) -> Self {
            Self {
                row: Mutex::new(Some(LocationEntry {
                    digest: digest.clone(),
                    phase,
                    fence: 1,
                    lease_until: chrono::Utc::now() + chrono::Duration::hours(1),
                })),
                asked: AtomicUsize::new(0),
            }
        }

        fn the_asked(&self) -> usize {
            self.asked.load(Ordering::SeqCst)
        }
    }

    /// A store whose native read session dies after the first part when the
    /// transfer is marked broken: the mid-transfer death of a source, spoken
    /// of by AC3, made observable.
    struct FragileSessionStore {
        inner: InMemoryBlobStore,
        broken: Arc<std::sync::atomic::AtomicBool>,
    }

    impl FragileSessionStore {
        /// The store with its content already in, and its transfers healthy
        /// until someone marks one broken.
        async fn holding(bytes: &[u8]) -> Self {
            let inner = InMemoryBlobStore::empty();
            inner.put(bytes).await.expect("el contenido se guarda");
            Self {
                inner,
                broken: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }
        }

        fn break_the_transfer(&self) {
            self.broken.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// The session that dies after the first part of a broken transfer, with
    /// its source's own error: `NotFound`. It never serves bytes of anyone
    /// else.
    struct FragileReadSession {
        inner: Box<dyn BlobReadSession>,
        broken: Arc<std::sync::atomic::AtomicBool>,
        served_chunks: usize,
    }

    #[async_trait]
    impl BlobReadSession for FragileReadSession {
        fn the_info(&self) -> &ReadSessionInfo {
            self.inner.the_info()
        }

        async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>, BlobError> {
            if self.broken.load(std::sync::atomic::Ordering::SeqCst) && self.served_chunks >= 1 {
                // The source died under the session's feet.
                return Err(BlobError::NotFound);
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
    impl BlobStore for FragileSessionStore {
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

        async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
            self.inner.verify(digest).await
        }

        fn opens_read_sessions(&self) -> bool {
            self.inner.opens_read_sessions()
        }

        async fn open_read(
            &self,
            digest: &ContentDigest,
            request: ReadRequest,
        ) -> Result<Box<dyn BlobReadSession>, BlobError> {
            let inner = self.inner.open_read(digest, request).await?;
            Ok(Box::new(FragileReadSession {
                inner,
                broken: Arc::clone(&self.broken),
                served_chunks: 0,
            }))
        }
    }

    #[async_trait]
    impl LocationJournal for CountingJournal {
        async fn location_of(
            &self,
            digest: &ContentDigest,
        ) -> Result<Option<LocationEntry>, CatalogError> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let row = self.row.lock().expect("la fila no esta envenenada");
            Ok(row
                .as_ref()
                .filter(|entry| entry.digest == *digest)
                .cloned())
        }

        async fn acquire_location(
            &self,
            _digest: &ContentDigest,
            _owner: &str,
            _lease_for: Duration,
            _now: chrono::DateTime<chrono::Utc>,
        ) -> Result<LocationLease, CatalogError> {
            Err(CatalogError::unavailable("the reads test holds no lease"))
        }

        async fn advance_location(
            &self,
            _lease: &LocationLease,
            _from: Phase,
            _to: Phase,
        ) -> Result<LocationEntry, CatalogError> {
            Err(CatalogError::unavailable("the reads test moves no row"))
        }

        async fn release_location(&self, _lease: &LocationLease) -> Result<(), CatalogError> {
            Err(CatalogError::unavailable("the reads test releases nothing"))
        }

        async fn digest_owners(
            &self,
            _digest: &ContentDigest,
        ) -> Result<Vec<(String, String)>, CatalogError> {
            Err(CatalogError::unavailable("the reads test names no owner"))
        }
    }

    fn the_bytes() -> Vec<u8> {
        b"a read session is served by one source, and only by one".to_vec()
    }

    async fn a_store_with(bytes: &[u8]) -> Arc<InMemoryBlobStore> {
        let store = Arc::new(InMemoryBlobStore::empty());
        store.put(bytes).await.expect("el contenido se guarda");
        store
    }

    async fn drain(session: &mut Box<dyn BlobReadSession>) -> Vec<u8> {
        let mut drained = Vec::new();
        while let Some(chunk) = session.next_chunk().await.expect("el trozo sale") {
            drained.extend_from_slice(&chunk);
        }
        drained
    }

    /// The session is resolved once, at open, and one source
    /// serves it whole. The journal is not asked per frame, and the origin
    /// --which does not hold the content at all-- is never consulted: if
    /// the reads had followed the journal per frame or mixed sources, the
    /// drain would have failed or the counter would have grown.
    #[tokio::test]
    async fn a_read_session_is_resolved_once_and_served_by_one_source() {
        let bytes = the_bytes();
        let digest = ContentDigest::of_bytes(&bytes);
        let origin = Arc::new(InMemoryBlobStore::empty());
        let destination = a_store_with(&bytes).await;
        let journal = Arc::new(CountingJournal::saying(&digest, Phase::Switched));
        let store = LocatedStore::new(
            origin as Arc<dyn BlobStore>,
            destination as Arc<dyn BlobStore>,
            journal.clone() as Arc<dyn LocationJournal>,
        );

        let mut session = store
            .open_read(&digest, ReadRequest::default())
            .await
            .expect("la sesion abre donde el journal dice");
        let served = drain(&mut session).await;
        assert_eq!(served, bytes, "la sesion entera sale del destino");
        assert_eq!(
            journal.the_asked(),
            1,
            "el journal se consulta una vez, al abrir, no por frame"
        );
    }

    /// The fallback belongs to the open, while nothing has
    /// been emitted, and it is only the fallback the journal authorizes:
    /// the row says `switched`, the destination holds nothing, the origin
    /// holds the content -- the open falls back to the origin and the
    /// session is born whole from there.
    #[tokio::test]
    async fn an_open_falls_back_before_the_first_byte_and_is_born_whole() {
        let bytes = the_bytes();
        let digest = ContentDigest::of_bytes(&bytes);
        let origin = a_store_with(&bytes).await;
        let destination = Arc::new(InMemoryBlobStore::empty());
        let journal = Arc::new(CountingJournal::saying(&digest, Phase::Switched));
        let store = LocatedStore::new(
            origin as Arc<dyn BlobStore>,
            destination as Arc<dyn BlobStore>,
            journal.clone() as Arc<dyn LocationJournal>,
        );

        let mut session = store
            .open_read(&digest, ReadRequest::default())
            .await
            .expect("la apertura recae en el origen");
        let served = drain(&mut session).await;
        assert_eq!(served, bytes, "el recaido sirve el contenido entero");
        assert_eq!(journal.the_asked(), 1, "una apertura, una consulta");
    }

    /// Once the session lives, its source is fixed. The
    /// destination's transfer dies **mid-stream**: the session aborts with
    /// the source's own error, and it never continues from the origin nor
    /// concatenates the two -- even though the origin holds the very same
    /// content, healthy, one ask away.
    #[tokio::test]
    async fn a_failing_transfer_is_not_silently_switched_to_the_other_source() {
        let bytes = the_bytes();
        let digest = ContentDigest::of_bytes(&bytes);
        let origin = a_store_with(&bytes).await;
        let destination = Arc::new(FragileSessionStore::holding(&bytes).await);
        let journal = Arc::new(CountingJournal::saying(&digest, Phase::Switched));
        let store = LocatedStore::new(
            origin as Arc<dyn BlobStore>,
            destination.clone() as Arc<dyn BlobStore>,
            journal as Arc<dyn LocationJournal>,
        );

        let mut session = store
            .open_read(&digest, ReadRequest::default())
            .await
            .expect("la sesion abre en el destino");
        session
            .next_chunk()
            .await
            .expect("el primer trozo sale del destino");

        // The destination's transfer dies under the session's feet.
        destination.break_the_transfer();

        let error = session.next_chunk().await.expect_err("la fuente murio");
        assert!(
            matches!(error, BlobError::NotFound),
            "la sesion aborta con el error de su fuente, no cambia de origen: {error}"
        );
    }

    /// The range of a session is the store's own range verdict,
    /// delivered through the pinned source.
    #[tokio::test]
    async fn a_read_session_by_interval_serves_exactly_the_interval() {
        let bytes = the_bytes();
        let digest = ContentDigest::of_bytes(&bytes);
        let origin = Arc::new(InMemoryBlobStore::empty());
        let destination = a_store_with(&bytes).await;
        let journal = Arc::new(CountingJournal::saying(&digest, Phase::Switched));
        let store = LocatedStore::new(
            origin as Arc<dyn BlobStore>,
            destination as Arc<dyn BlobStore>,
            Arc::clone(&journal) as Arc<dyn LocationJournal>,
        );

        let mut session = store
            .open_read(
                &digest,
                ReadRequest {
                    range: Some(ReadRange {
                        offset: 2,
                        length: 9,
                    }),
                    expected_length: Some(bytes.len() as u64),
                },
            )
            .await
            .expect("la sesion de tramo abre");
        let served = drain(&mut session).await;
        assert_eq!(served, bytes[2..11], "el tramo pedido, nada mas");
        assert_eq!(session.the_info().total_length, bytes.len() as u64);
        assert_eq!(journal.the_asked(), 1);
    }

    /// The evidence of a content travels with the store: the write
    /// lands in the origin -- where the bytes of a publication land --
    /// and the read finds it wherever it was written.
    ///
    /// Without this the per-fragment route would be INERT on the
    /// located lane: the seal would fail on a store that refuses
    /// sidecars, the content would keep the strict route, and the
    /// deployment would have declared an opt-in that silently did
    /// nothing.
    #[tokio::test]
    async fn the_evidence_travels_with_the_store_that_holds_the_bytes() {
        let bytes = the_bytes();
        let digest = ContentDigest::of_bytes(&bytes);
        let origin = Arc::new(InMemoryBlobStore::empty());
        let destination = a_store_with(&bytes).await;
        let journal = Arc::new(CountingJournal::saying(&digest, Phase::Origin));
        let store = LocatedStore::new(
            Arc::clone(&origin) as Arc<dyn BlobStore>,
            destination as Arc<dyn BlobStore>,
            Arc::clone(&journal) as Arc<dyn LocationJournal>,
        );
        let name = "manifests/00";
        let evidence = b"the evidence of the content".to_vec();

        store
            .put_sidecar(name, &evidence)
            .await
            .expect("the evidence is written");
        assert!(
            origin
                .get_sidecar(name)
                .await
                .expect("the evidence is read")
                .is_some(),
            "the evidence lands in the origin, where the bytes of a publication land"
        );
        assert_eq!(
            store.get_sidecar(name).await.expect("the evidence is read"),
            Some(evidence.clone()),
            "the evidence is found where it was written"
        );
        assert_eq!(
            store
                .get_sidecar_bounded(name, evidence.len())
                .await
                .expect("the evidence is read"),
            Some(evidence),
            "the bounded read finds it too"
        );
        assert!(
            store
                .get_sidecar("manifests/01")
                .await
                .expect("the missing evidence is read")
                .is_none(),
            "an evidence that is not there is not there"
        );
    }
}
