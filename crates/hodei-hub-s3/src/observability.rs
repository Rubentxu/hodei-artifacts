//! The observability of the routes: the counters they spend and the
//! diagnostic that aggregates them.
//!
//! The counters are the substrate of this module. Every site that talks
//! to the object store increments exactly its own counter, so a route's
//! cost is READ, not inferred: the write route counts the seven
//! object-store operations and the barrier's wait, the read route counts
//! the GETs, the HEADs and the bytes it served, and the publications
//! count their typed settlements apart from the operations they spent.
//! The counters live on the store and travel (shared) into every
//! session it opens, so the whole route's cost is one snapshot.
//!
//! The diagnostic AGGREGATES those counters into one readable report,
//! labels them with a CLOSED and BOUNDED vocabulary, and derives a
//! brief advice whose every claim cites a MEASURED counter. It adds NO
//! instrumentation of its own.
//!
//! The contract answers one falsable question: no advice may claim
//! real performance from a theoretical counter. Declared configuration
//! -- the write route's limits and the backend's declared matrix --
//! travels as PROVENANCE and bounds, explicitly labeled `declared`,
//! never as evidence. What nobody measured is shown as unknown, never
//! as zero dressed up.
//!
//! Labels never carry content: no digest, URL, account or secret can
//! enter the diagnosis, because the vocabulary is a closed set of
//! static words and every number in it is a counter. The consumer of
//! this snapshot is the deployment doctor of the family that does not
//! exist yet; the snapshot is consumable without coupling to it, and no
//! second doctor lives here.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use hodei_hub::RangeIntegritySnapshot;
use hodei_hub::blob::WriteHashLedger;

use crate::capabilities::S3Capabilities;
use crate::store::S3BlobStore;

/// The counters of one store's write route (HSP-412 AC4): every site
/// that talks to the object store on a publication increments exactly
/// its own counter, so a route's cost is READ, not inferred -- the small
/// route is one `put`, the staging route is create + parts + complete +
/// copy, the direct route is create + parts + complete and no copy, and
/// a refused or abandoned route leaves its abort visible. The counters
/// live on the store and travel (shared) into every session it opens.
#[derive(Debug, Default)]
pub struct WriteRouteCounters {
    puts: AtomicU64,
    multipart_creates: AtomicU64,
    part_uploads: AtomicU64,
    part_copies: AtomicU64,
    completes: AtomicU64,
    copies: AtomicU64,
    aborts: AtomicU64,
    /// The write route's hasher ledger (HSP-414 AC4): the deliberate
    /// SHA-256 starts of the sessions this store opens, and of the
    /// staged verifications a cold publication runs. One ordinary
    /// upload worth exactly ONE start: the session's hasher is the
    /// single owner of the identity digest (HSP-414 AC1).
    hash_ledger: WriteHashLedger,
    /// Gate acquisitions (HSP-414 AC4): every take of the publication
    /// barrier, committed or collected through it, is counted with the
    /// time acquiring it cost.
    gate_waits: AtomicU64,
    gate_wait_nanos: AtomicU64,
    /// The settlement verdicts of the publications this store ran:
    /// what actually happened at the destination, counted where it was
    /// proven, so the honest outcome is read and never inferred.
    settlements: SettlementCounters,
    /// The staging objects the publications dropped after their
    /// terminal verdict, and the drops that failed: the cleanup is a
    /// result of its own, counted apart from the publication it
    /// followed.
    staging_drops: AtomicU64,
    staging_drop_failures: AtomicU64,
}

/// One instant of the staging cleanups: what the drops of the staging
/// objects did. The cleanup of a publication is a result of its OWN,
/// and it is counted apart from the publication it followed: a
/// publication that completed stays completed, whatever became of its
/// staging, and a staging that stayed is the reaper's business.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StagingCleanupSnapshot {
    /// The staging objects dropped after their publication reached a
    /// terminal verdict.
    pub dropped: u64,
    /// The drops that failed: the staging stayed, and nobody was told
    /// so through the publication's verdict.
    pub failed: u64,
}

/// The counters of the publication settlements: one counter per typed
/// verdict of the single publication strategy, plus the refusal kinds
/// that fed it. They live inside the write route's counters and travel
/// shared with every session, the same way the rest do.
#[derive(Debug, Default)]
struct SettlementCounters {
    written_under_condition: AtomicU64,
    written_verified: AtomicU64,
    settled_deduplicated: AtomicU64,
    settled_repaired: AtomicU64,
    settled_unsettled: AtomicU64,
    refused_precondition: AtomicU64,
    refused_conflict: AtomicU64,
    refused_lost_acks: AtomicU64,
}

/// One instant of the publication settlements: the typed verdict every
/// publication ended in, and the refusal kinds that fed the settle.
/// Where `settled_unsettled` grows, a write's fate is unknown and
/// nothing was retried blind -- the verdict the caller owns the retry
/// of. The counts are the observable form of the publication's typed
/// result: what happened is read, never guessed from a bare `Ok`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PublicationSettlements {
    /// Publications whose write went in where an accredited
    /// create-if-absent condition proved the destination free.
    pub written_under_condition: u64,
    /// Publications whose write went in without a proven-free
    /// destination, and whose bytes at the destination answered before
    /// the verdict stood.
    pub written_verified: u64,
    /// Refused -- or acknowledgment-lost -- writes whose occupant
    /// proved to be exactly the content: the dedupe, with the proof
    /// named by the verdict that raised it.
    pub settled_deduplicated: u64,
    /// Refused -- or acknowledgment-lost -- writes whose occupant was
    /// NOT the content, repaired once through the normal path.
    pub settled_repaired: u64,
    /// Writes whose fate could not be settled: no verdict about the
    /// destination, nothing retried blind.
    pub settled_unsettled: u64,
    /// Writes refused by the 412 the server evaluated.
    pub refused_precondition: u64,
    /// Writes refused by the 409 the reference documents for
    /// concurrent conditional writers.
    pub refused_conflict: u64,
    /// Writes whose answer never arrived: settled by looking, never by
    /// failing on the spot.
    pub refused_lost_acks: u64,
}

/// One instant of [`WriteRouteCounters`]: the numbers the decision's
/// witness reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WriteRouteSnapshot {
    /// `PutObject` calls: the small route's write, the empty content's
    /// write, and the repairs.
    pub put_object: u64,
    /// `CreateMultipartUpload` calls: staging sessions whose first part
    /// flew, direct sessions' materializations, and multipart copies.
    pub create_multipart: u64,
    /// `UploadPart` calls.
    pub upload_part: u64,
    /// `UploadPartCopy` calls (the multipart copy of a >5 GiB staging).
    pub upload_part_copy: u64,
    /// `CompleteMultipartUpload` calls, refused ones included: an
    /// attempt is an operation spent, whatever its verdict.
    pub complete_multipart: u64,
    /// `CopyObject` calls: the staging route's publication, the repairs
    /// and the stamp renewals.
    pub copy_object: u64,
    /// `AbortMultipartUpload` calls: the routes that died before or at
    /// the commit, and the reaper's leftovers.
    pub abort_multipart: u64,
    /// The deliberate SHA-256 starts of the write route (HSP-414 AC4):
    /// one ordinary upload worth exactly ONE, the session's own.
    pub hashers_started: u64,
    /// Barrier acquisitions (HSP-414 AC4): every take of the
    /// publication barrier, whoever took it.
    pub gate_lock_waits: u64,
    /// The total nanoseconds acquiring the barrier cost (HSP-414 AC4):
    /// the waiting the publications and the collector's passes did, so
    /// the reduction of the critical section is contrasted without a
    /// bench.
    pub gate_lock_wait_nanos: u64,
}

impl WriteRouteSnapshot {
    /// The total object-store operations the route decision spent. The
    /// "double of operations" the races are held to: a converged race
    /// costs its writes and its aborts, and nothing invisible.
    pub fn the_total_operations(&self) -> u64 {
        self.put_object
            + self.create_multipart
            + self.upload_part
            + self.upload_part_copy
            + self.complete_multipart
            + self.copy_object
            + self.abort_multipart
    }
}

/// The memory limits the route decision lives under (HSP-412 AC4): the
/// small threshold, the session's buffer shape and its ceiling. Declared
/// next to the counters so a route report says both what it spent and
/// under what bounds it spent it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteRouteLimits {
    /// Content of up to this size publishes with one conditional PUT.
    pub small_object_threshold: usize,
    /// The part size of the multipart route; the small path's buffer is
    /// this same reservation, which is why the threshold never exceeds
    /// it.
    pub part_size: usize,
    /// How many parts one session allows in flight before waiting.
    pub max_inflight_parts: usize,
    /// The memory ceiling per in-progress session:
    /// `part_size * max_inflight_parts`.
    pub the_memory_per_session: usize,
}

impl WriteRouteCounters {
    pub(crate) fn the_put(&self) {
        self.puts.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn the_multipart_created(&self) {
        self.multipart_creates.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn the_part_uploaded(&self) {
        self.part_uploads.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn the_part_copied(&self) {
        self.part_copies.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn the_complete_attempted(&self) {
        self.completes.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn the_copied(&self) {
        self.copies.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn the_aborted(&self) {
        self.aborts.fetch_add(1, Ordering::Relaxed);
    }

    /// One barrier acquisition more, with the time taking it cost.
    pub(crate) fn the_gate_waited(&self, waited: std::time::Duration) {
        self.gate_waits.fetch_add(1, Ordering::Relaxed);
        self.gate_wait_nanos
            .fetch_add(waited.as_nanos() as u64, Ordering::Relaxed);
    }

    pub(crate) fn the_written_under_condition(&self) {
        self.settlements
            .written_under_condition
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn the_written_verified(&self) {
        self.settlements
            .written_verified
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn the_settled_deduplicated(&self) {
        self.settlements
            .settled_deduplicated
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn the_settled_repaired(&self) {
        self.settlements
            .settled_repaired
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn the_settled_unsettled(&self) {
        self.settlements
            .settled_unsettled
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn the_refused_precondition(&self) {
        self.settlements
            .refused_precondition
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn the_refused_conflict(&self) {
        self.settlements
            .refused_conflict
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn the_refused_lost_ack(&self) {
        self.settlements
            .refused_lost_acks
            .fetch_add(1, Ordering::Relaxed);
    }

    /// The staging object was dropped after a terminal publication.
    pub(crate) fn the_staging_dropped(&self) {
        self.staging_drops.fetch_add(1, Ordering::Relaxed);
    }

    /// The staging object could not be dropped: the cleanup failed on
    /// its own, and the publication's verdict is untouched by it.
    pub(crate) fn the_staging_drop_failed(&self) {
        self.staging_drop_failures.fetch_add(1, Ordering::Relaxed);
    }

    /// One deliberate hash start more: the session's own hasher is the
    /// single owner of the identity digest, and the ledger counts it.
    pub(crate) fn one_more_hasher(&self) {
        self.hash_ledger.one_more_hasher();
    }

    /// The ledger of the deliberate hash starts: the route's own witness
    /// of how many identity digests were begun.
    pub(crate) fn the_hash_ledger(&self) -> &WriteHashLedger {
        &self.hash_ledger
    }

    /// The instant of the counters.
    pub fn the_snapshot(&self) -> WriteRouteSnapshot {
        let of = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        WriteRouteSnapshot {
            put_object: of(&self.puts),
            create_multipart: of(&self.multipart_creates),
            upload_part: of(&self.part_uploads),
            upload_part_copy: of(&self.part_copies),
            complete_multipart: of(&self.completes),
            copy_object: of(&self.copies),
            abort_multipart: of(&self.aborts),
            hashers_started: self.hash_ledger.the_started(),
            gate_lock_waits: of(&self.gate_waits),
            gate_lock_wait_nanos: of(&self.gate_wait_nanos),
        }
    }

    /// The instant of the staging cleanups: the drops that happened and
    /// the drops that failed, counted apart from the publications they
    /// followed.
    pub fn the_staging_cleanup_snapshot(&self) -> StagingCleanupSnapshot {
        let of = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        StagingCleanupSnapshot {
            dropped: of(&self.staging_drops),
            failed: of(&self.staging_drop_failures),
        }
    }

    /// The instant of the publication settlements: the typed verdicts
    /// and the refusal kinds, counted where they were proven.
    pub fn the_settlements(&self) -> PublicationSettlements {
        let of = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        PublicationSettlements {
            written_under_condition: of(&self.settlements.written_under_condition),
            written_verified: of(&self.settlements.written_verified),
            settled_deduplicated: of(&self.settlements.settled_deduplicated),
            settled_repaired: of(&self.settlements.settled_repaired),
            settled_unsettled: of(&self.settlements.settled_unsettled),
            refused_precondition: of(&self.settlements.refused_precondition),
            refused_conflict: of(&self.settlements.refused_conflict),
            refused_lost_acks: of(&self.settlements.refused_lost_acks),
        }
    }
}

/// The counters of one store's READ route (HSP-415 AC#1): every wire
/// operation the reads spend is counted at the attempt -- the GET
/// whole, the Range GET, the HEAD, whatever its verdict -- and the
/// bytes actually served are counted as they are delivered, so the
/// read cost is READ, not inferred. The integrity verdicts the read
/// route raises -- a digest that does not match (`Corrupted`) or a
/// length that lied (`LengthMismatch`) -- are counted too: an
/// observable refusal, never a silent one. The counters live on the
/// store and travel (shared) into every read session it opens, the
/// same way the write route's do.
#[derive(Debug, Default)]
pub struct ReadRouteCounters {
    gets: AtomicU64,
    range_gets: AtomicU64,
    heads: AtomicU64,
    bytes_served: AtomicU64,
    integrity_failures: AtomicU64,
}

/// One instant of [`ReadRouteCounters`]: the numbers the read route's
/// diagnostic reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReadRouteSnapshot {
    /// Whole-object `GetObject` calls, attempted ones included.
    pub gets: u64,
    /// `GetObject` calls with a Range, attempted ones included.
    pub range_gets: u64,
    /// `HeadObject` calls, attempted ones included.
    pub heads: u64,
    /// The bytes the read route actually served, whole and ranged,
    /// delivered to the caller.
    pub bytes_served: u64,
    /// The read route's integrity verdicts: `Corrupted` digests and
    /// `LengthMismatch` lies the route refused to serve past.
    pub integrity_failures: u64,
}

impl ReadRouteCounters {
    pub(crate) fn the_get(&self) {
        self.gets.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn the_range_get(&self) {
        self.range_gets.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn the_head(&self) {
        self.heads.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn the_bytes_served(&self, bytes: u64) {
        self.bytes_served.fetch_add(bytes, Ordering::Relaxed);
    }

    pub(crate) fn the_integrity_failure(&self) {
        self.integrity_failures.fetch_add(1, Ordering::Relaxed);
    }

    /// The instant of the counters.
    pub fn the_snapshot(&self) -> ReadRouteSnapshot {
        let of = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        ReadRouteSnapshot {
            gets: of(&self.gets),
            range_gets: of(&self.range_gets),
            heads: of(&self.heads),
            bytes_served: of(&self.bytes_served),
            integrity_failures: of(&self.integrity_failures),
        }
    }
}

/// The closed vocabulary of the operation labels. Twelve words: the
/// write route's seven object-store operations and the read route's
/// three, exactly as [`WriteRouteSnapshot`] and [`ReadRouteSnapshot`]
/// count them, plus the two outcomes the range accounting
/// distinguishes. Content (digests, URLs, accounts, secrets) has no
/// word here, and cannot: the set is closed.
pub const THE_LABELS: [&str; 12] = [
    "put_object",
    "create_multipart",
    "upload_part",
    "upload_part_copy",
    "complete_multipart",
    "copy_object",
    "abort_multipart",
    "get",
    "head",
    "range_get",
    "manifest_range",
    "strict_fallback",
];

/// The closed vocabulary of the advice codes: five sightings the
/// measured counters can name today. A sighting that would need a
/// counter nobody counts is not here -- and not invented.
pub const THE_ADVICE_CODES: [&str; 5] = [
    "gate_waited",
    "writes_copied",
    "routes_aborted",
    "strict_fallback_majority",
    "integrity_failures_observed",
];

/// The MEASURED fields, by name: the only identifiers an advice may
/// cite as evidence. Ten belong to [`WriteRouteSnapshot`], five to
/// [`ReadRouteSnapshot`], five to `RangeIntegritySnapshot` --
/// `bytes_served` names both the read route's delivered bytes and the
/// range route's, and it is listed once. The declared bounds
/// (`part_size`, the profile, the capability states) are outside this
/// list on purpose: they are provenance, not performance.
pub const THE_MEASURED_FIELDS: [&str; 19] = [
    "put_object",
    "create_multipart",
    "upload_part",
    "upload_part_copy",
    "complete_multipart",
    "copy_object",
    "abort_multipart",
    "hashers_started",
    "gate_lock_waits",
    "gate_lock_wait_nanos",
    "gets",
    "range_gets",
    "heads",
    "bytes_served",
    "integrity_failures",
    "manifest_ranges_served",
    "strict_fallbacks",
    "blocks_read",
    "source_bytes_read",
];

/// The read route's reading (HSP-415 AC#1), verbatim from
/// [`ReadRouteSnapshot`]: the wire operations the reads spent, the
/// bytes actually delivered, and the integrity verdicts the route
/// raised. All measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReadReading {
    /// Whole-object `GetObject` calls.
    pub gets: u64,
    /// Ranged `GetObject` calls.
    pub range_gets: u64,
    /// `HeadObject` calls.
    pub heads: u64,
    /// The bytes the read route actually served.
    pub bytes_served: u64,
    /// The integrity verdicts the read route raised (`Corrupted`
    /// digests, `LengthMismatch` lies).
    pub integrity_failures: u64,
}

/// One label of the bounded vocabulary, bound to its counter's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationLabel {
    /// `PutObject` calls: the small route's write, the empty content's
    /// write, and the repairs.
    PutObject,
    /// `CreateMultipartUpload` calls.
    CreateMultipart,
    /// `UploadPart` calls.
    UploadPart,
    /// `UploadPartCopy` calls.
    UploadPartCopy,
    /// `CompleteMultipartUpload` calls, refused ones included.
    CompleteMultipart,
    /// `CopyObject` calls.
    CopyObject,
    /// `AbortMultipartUpload` calls.
    AbortMultipart,
    /// Whole-object `GetObject` calls of the read route (HSP-415).
    Get,
    /// `HeadObject` calls of the read route (HSP-415).
    Head,
    /// Ranged `GetObject` calls of the read route (HSP-415).
    RangeGet,
    /// A range served through verified manifest blocks (HSP-417).
    ManifestRange,
    /// A range that took the conservative strict fallback (HSP-417).
    StrictFallback,
}

impl OperationLabel {
    /// The word of the bounded vocabulary.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PutObject => "put_object",
            Self::CreateMultipart => "create_multipart",
            Self::UploadPart => "upload_part",
            Self::UploadPartCopy => "upload_part_copy",
            Self::CompleteMultipart => "complete_multipart",
            Self::CopyObject => "copy_object",
            Self::AbortMultipart => "abort_multipart",
            Self::Get => "get",
            Self::Head => "head",
            Self::RangeGet => "range_get",
            Self::ManifestRange => "manifest_range",
            Self::StrictFallback => "strict_fallback",
        }
    }
}

/// The code of one advice, from the closed vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdviceCode {
    /// The publication barrier cost measured waiting.
    GateWaited,
    /// The route spent server-side copy operations.
    WritesCopied,
    /// Multipart routes died before or at the commit.
    RoutesAborted,
    /// Most measured range reads took the strict fallback.
    StrictFallbackMajority,
    /// The read route refused content whose digest or length lied.
    IntegrityFailuresObserved,
}

impl AdviceCode {
    /// The word of the bounded vocabulary.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::GateWaited => "gate_waited",
            Self::WritesCopied => "writes_copied",
            Self::RoutesAborted => "routes_aborted",
            Self::StrictFallbackMajority => "strict_fallback_majority",
            Self::IntegrityFailuresObserved => "integrity_failures_observed",
        }
    }
}

/// The barrier's reading: acquisitions counted (HSP-414), nanos
/// measured, and the average ONLY when an acquisition was measured --
/// zero acquisitions render `None` (unknown), never a zero average.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateReading {
    /// Every take of the publication barrier (HSP-414 AC4).
    pub acquisitions: u64,
    /// The total nanos acquiring the barrier cost (HSP-414 AC4).
    pub total_wait_nanos: u64,
    /// `total / acquisitions`, when at least one acquisition was
    /// measured; `None` (unknown) otherwise.
    pub average_wait_nanos: Option<u64>,
}

/// The range route's reading, verbatim from the HSP-417 accounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeReading {
    /// Ranges served through verified blocks.
    pub manifest_ranges_served: u64,
    /// Ranges that took the conservative strict route.
    pub strict_fallbacks: u64,
    /// Whole blocks read and verified.
    pub blocks_read: u64,
    /// Bytes the source served for the manifest ranges.
    pub source_bytes_read: u64,
    /// Bytes served to the client.
    pub bytes_served: u64,
}

/// The backend's DECLARED provenance: the profile's family, who said
/// what it says, and the operations nothing accredits (unknown
/// included: unknown is not a pass). This is bounds and provenance,
/// explicitly NOT measured evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendProvenance {
    /// The declared family name of the profile.
    pub profile: &'static str,
    /// Who declared it, and against which version.
    pub declared_by: &'static str,
    /// Every operation whose declared state does not accredit, as
    /// `(operation, state)` pairs of the capability vocabulary.
    pub not_accredited: Vec<(&'static str, &'static str)>,
}

/// One brief advice: a coded sighting, one actionable sentence, and
/// the MEASURED fields it rests on. The evidence list is the contract:
/// a test holds every advice to it, so no declared bound can ever
/// masquerade as a measured performance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advice {
    /// The coded sighting, from [`THE_ADVICE_CODES`].
    pub code: AdviceCode,
    /// One actionable sentence, factual: the counters are facts, not
    /// certified throughput.
    pub text: &'static str,
    /// The measured fields the sighting rests on, from
    /// [`THE_MEASURED_FIELDS`].
    pub evidence: &'static [&'static str],
}

/// The data plane's cost diagnostic at one instant: the write route's
/// measured counters, labeled with the bounded vocabulary; the gate's
/// measured reading; the read route's measured reading (gets, heads,
/// ranges, bytes served, integrity verdicts); the range accounting's
/// measured reading when somebody holds it; and the DECLARED
/// provenance and bounds next to them, labeled for what they are.
#[derive(Debug, Clone)]
pub struct WriteRouteDiagnostic {
    /// The write route's operations, each with its counter's value.
    pub operations: Vec<(OperationLabel, u64)>,
    /// The deliberate SHA-256 starts of the write route (HSP-414).
    pub hashers_started: u64,
    /// The publication barrier's reading.
    pub gate: GateReading,
    /// The read route's reading (HSP-415 AC#1): gets, heads, ranges,
    /// bytes served and integrity verdicts.
    pub reads: ReadReading,
    /// The range integrity reading; `None` when nobody measured it --
    /// shown as unknown, never as zero.
    pub range: Option<RangeReading>,
    /// The route's DECLARED limits: the bounds the counters were spent
    /// under.
    pub limits: WriteRouteLimits,
    /// The backend's DECLARED provenance.
    pub backend: BackendProvenance,
}

impl WriteRouteDiagnostic {
    /// The diagnostic of one instant next to its declared bounds and
    /// the backend's declared matrix: the write route's snapshot, the
    /// read route's snapshot, and the range accounting's reading when
    /// the caller holds one. The counters travel verbatim: this is
    /// aggregation, not interpretation.
    pub fn of(
        snapshot: WriteRouteSnapshot,
        reads: ReadRouteSnapshot,
        limits: WriteRouteLimits,
        capabilities: &S3Capabilities,
        range: Option<RangeIntegritySnapshot>,
    ) -> Self {
        let operations = vec![
            (OperationLabel::PutObject, snapshot.put_object),
            (OperationLabel::CreateMultipart, snapshot.create_multipart),
            (OperationLabel::UploadPart, snapshot.upload_part),
            (OperationLabel::UploadPartCopy, snapshot.upload_part_copy),
            (
                OperationLabel::CompleteMultipart,
                snapshot.complete_multipart,
            ),
            (OperationLabel::CopyObject, snapshot.copy_object),
            (OperationLabel::AbortMultipart, snapshot.abort_multipart),
            (OperationLabel::Get, reads.gets),
            (OperationLabel::Head, reads.heads),
            (OperationLabel::RangeGet, reads.range_gets),
        ];
        Self {
            hashers_started: snapshot.hashers_started,
            gate: GateReading {
                acquisitions: snapshot.gate_lock_waits,
                total_wait_nanos: snapshot.gate_lock_wait_nanos,
                average_wait_nanos: (snapshot.gate_lock_waits > 0)
                    .then(|| snapshot.gate_lock_wait_nanos / snapshot.gate_lock_waits),
            },
            reads: ReadReading {
                gets: reads.gets,
                range_gets: reads.range_gets,
                heads: reads.heads,
                bytes_served: reads.bytes_served,
                integrity_failures: reads.integrity_failures,
            },
            range: range.map(|range| RangeReading {
                manifest_ranges_served: range.manifest_ranges_served,
                strict_fallbacks: range.strict_fallbacks,
                blocks_read: range.blocks_read,
                source_bytes_read: range.source_bytes_read,
                bytes_served: range.bytes_served,
            }),
            limits,
            backend: BackendProvenance {
                profile: capabilities.profile().name(),
                declared_by: capabilities.the_source(),
                not_accredited: capabilities
                    .the_limits()
                    .into_iter()
                    .filter(|(_, state)| !state.accredits())
                    .map(|(operation, state)| (operation.as_str(), state.as_str()))
                    .collect(),
            },
            operations,
        }
    }

    /// The diagnostic of a live store, whose counters are shared by
    /// every session it opened: one instant of the whole route. The
    /// range accounting lives where the reads are wired; its snapshot
    /// arrives from the caller, consumed as it is.
    pub fn of_store(store: &S3BlobStore, range: Option<RangeIntegritySnapshot>) -> Self {
        Self::of(
            store.the_write_route_snapshot(),
            store.the_read_route_snapshot(),
            store.the_write_route_limits(),
            store.capabilities(),
            range,
        )
    }

    /// The total object-store operations the route spent.
    pub fn the_total_operations(&self) -> u64 {
        self.operations
            .iter()
            .fold(0u64, |total, (_, count)| total.saturating_add(*count))
    }

    /// The brief advice, derived ONLY from the measured counters. A
    /// quiet set of counters advises nothing: absence of advice is the
    /// honest answer, and `unknown` is never dressed up as a sighting.
    pub fn the_advice(&self) -> Vec<Advice> {
        let mut advice = Vec::new();
        if self.gate.total_wait_nanos > 0 {
            advice.push(Advice {
                code: AdviceCode::GateWaited,
                text: "the publication barrier was waited on: keep the critical \
                       section small and check who else takes the gate before adding \
                       concurrency",
                evidence: &["gate_lock_waits", "gate_lock_wait_nanos"],
            });
        }
        let copies = the_count_of(self, OperationLabel::CopyObject)
            .saturating_add(the_count_of(self, OperationLabel::UploadPartCopy));
        if copies > 0 {
            advice.push(Advice {
                code: AdviceCode::WritesCopied,
                text: "the route spent server-side copy operations: the staging \
                       route replicates bytes on the object store by design; confirm \
                       this deployment intends the extra copy",
                evidence: &["copy_object", "upload_part_copy"],
            });
        }
        if the_count_of(self, OperationLabel::AbortMultipart) > 0 {
            advice.push(Advice {
                code: AdviceCode::RoutesAborted,
                text: "multipart routes died before or at the commit: if aborts \
                       cluster, look at the refusals and the cancellations around \
                       them",
                evidence: &["abort_multipart"],
            });
        }
        if let Some(range) = &self.range
            && range.strict_fallbacks > range.manifest_ranges_served
        {
            advice.push(Advice {
                code: AdviceCode::StrictFallbackMajority,
                text: "most measured range reads fell back to the strict route: the \
                       manifest evidence was absent or obsolete for these reads; \
                       check the sidecar lifecycle",
                evidence: &["manifest_ranges_served", "strict_fallbacks"],
            });
        }
        if self.reads.integrity_failures > 0 {
            advice.push(Advice {
                code: AdviceCode::IntegrityFailuresObserved,
                text: "the read route refused content whose digest or length lied: \
                       those bytes were not served past the verdict; look at the \
                       source that stored them and at who wrote them",
                evidence: &["integrity_failures"],
            });
        }
        advice
    }
}

/// The counter of one label in a diagnostic.
fn the_count_of(diagnostic: &WriteRouteDiagnostic, label: OperationLabel) -> u64 {
    diagnostic
        .operations
        .iter()
        .find(|(candidate, _)| *candidate == label)
        .map(|(_, count)| *count)
        .unwrap_or(0)
}

impl fmt::Display for WriteRouteDiagnostic {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(formatter, "data plane diagnostic (write route, measured)")?;
        write!(
            formatter,
            "backend: {}, declared by {}",
            self.backend.profile, self.backend.declared_by
        )?;
        writeln!(formatter)?;
        write!(formatter, "operations (measured):")?;
        for (label, count) in &self.operations {
            write!(formatter, " {}={count}", label.as_str())?;
        }
        writeln!(formatter)?;
        writeln!(
            formatter,
            "hashers started (measured): {}",
            self.hashers_started
        )?;
        match self.gate.average_wait_nanos {
            Some(average) => writeln!(
                formatter,
                "gate (measured): {} acquisitions, {} ns total, average wait {average} ns",
                self.gate.acquisitions, self.gate.total_wait_nanos
            )?,
            None => writeln!(
                formatter,
                "gate (measured): {} acquisitions, {} ns total, average wait unknown",
                self.gate.acquisitions, self.gate.total_wait_nanos
            )?,
        }
        writeln!(
            formatter,
            "reads (measured): get={} range_get={} head={} bytes_served={} \
             integrity_failures={}",
            self.reads.gets,
            self.reads.range_gets,
            self.reads.heads,
            self.reads.bytes_served,
            self.reads.integrity_failures
        )?;
        match &self.range {
            Some(range) => writeln!(
                formatter,
                "range integrity (measured): manifest_range={} strict_fallback={} \
                 blocks_read={} source_bytes_read={} bytes_served={}",
                range.manifest_ranges_served,
                range.strict_fallbacks,
                range.blocks_read,
                range.source_bytes_read,
                range.bytes_served
            )?,
            None => writeln!(formatter, "range integrity (measured): not measured")?,
        }
        writeln!(
            formatter,
            "limits (declared): small_object_threshold={} part_size={} \
             max_inflight_parts={} the_memory_per_session={}",
            self.limits.small_object_threshold,
            self.limits.part_size,
            self.limits.max_inflight_parts,
            self.limits.the_memory_per_session
        )?;
        if self.backend.not_accredited.is_empty() {
            writeln!(formatter, "backend not accredited (declared): none")?;
        } else {
            write!(formatter, "backend not accredited (declared):")?;
            for (operation, state) in &self.backend.not_accredited {
                write!(formatter, " {operation}={state}")?;
            }
            writeln!(formatter)?;
        }
        let advice = self.the_advice();
        if advice.is_empty() {
            writeln!(formatter, "advice: none (the measured counters are quiet)")?;
        } else {
            for advice in &advice {
                writeln!(
                    formatter,
                    "advice ({}): {}",
                    advice.code.as_str(),
                    advice.text
                )?;
            }
        }
        Ok(())
    }
}
