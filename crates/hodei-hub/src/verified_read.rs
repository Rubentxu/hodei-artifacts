//! The verified read (HSP-405, LST-03): **no byte of client content goes
//! out before the SHA-256 and the length of exactly what is about to be
//! served have been checked**.
//!
//! One strict contract, with two routes and one refusal:
//!
//! - **Small**: a reserved buffer and a **bounded** verifying read. The
//!   reservation names the declared length, so the read may never hold
//!   more than it admitted: the native read session fixes object and
//!   expected length before the first byte, the frames stream once into
//!   the reserved buffer while the digest is hashed incrementally, and a
//!   source that would carry the read past the declared length is
//!   refused mid-flight -- the excess is never held, and the verdict is
//!   the contradiction, never a guess. On a match, the verified bytes
//!   are handed out only after the digest and the length are settled.
//! - **Large**: a **private spool** under the data-plane budget. The
//!   native read session (HSP-401) fixes object and expected length
//!   before the first byte; the chunks stream once, are hashed
//!   incrementally and land in a spool file this module created for
//!   itself (`create_new`, `0o600`, in a `0o700` directory of the
//!   caller's choosing; the writes run on the blocking pool, never on
//!   the executor). When the session is exhausted, the digest is
//!   settled: on a mismatch the spool dies and `Corrupted` comes back
//!   without a byte served; on a match the verified spool serves. A
//!   streaming serving opens its private name **once**, proves the
//!   opened file's identity (same device, same inode, same size)
//!   against the descriptor the verification wrote, and reads every
//!   chunk of the transfer from that one descriptor -- no per-fragment
//!   reopening, and with a descriptor held, a swap behind the name
//!   cannot touch what is being read. One-shot intervals reopen the
//!   name and prove it per call. The
//!   mutable-name hazard -- another writer changing the bytes behind a
//!   shared path between the hash and the delivery -- does not exist for
//!   a name that only this read ever holds, and the identity proof makes
//!   it a refusal instead of a guess even if it did.
//! - **Refusal over degradation**: without a block manifest, a strict
//!   range verifies the whole artifact first and then serves the interval
//!   from what is verified. If the artifact does not fit the declared
//!   spool, the answer is the explicit refusal
//!   ([`VerifiedReadError::SpoolExceeds`] or
//!   [`VerifiedReadError::SpoolSaturated`]) -- never a silent fall back
//!   to an unverified range.
//!
//! What this module refuses to do:
//!
//! - **Trusted streaming** is a *different* contract -- bytes on the wire
//!   while a hash runs -- and it is **disabled at birth**: asking for it
//!   answers [`VerifiedReadError::TrustedStreamingDisabled`]. A server
//!   checksum, TLS, an ETag or a piece of metadata is not a SHA-256 of
//!   the content, and a stream that hashes as it goes is not
//!   pre-verification: its frames are out of the process before the
//!   verdict exists.
//! - Mixing origins: a verified read is bound to **one** digest of **one**
//!   store for its whole life; the verified spool serves from its own
//!   private file -- identity-proved on every read -- and from no other
//!   source.
//!
//! The budget is consumed, not re-declared (HSP-403): the caller wires a
//! [`VerifiedReadGate`] over the joint data-plane budget, and the buffer
//! and the spool draw from it. Passing no gate declares the read
//! unbounded -- the fixture mode, not the deployment mode.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use hodei_evidence::ContentDigest;
use sha2::Digest as _;

use crate::blob::{BlobError, BlobReadSession, BlobStore, READ_CHUNK_CEILING_BYTES, ReadRequest};

/// How many bytes one serving chunk of a verified spool carries at most.
pub const SPOOL_CHUNK_BYTES: u64 = 64 * 1024;

/// The contract a caller may ask a read for.
///
/// There is exactly one enabled: strict pre-verification. The other is a
/// name for a different promise, kept here so that the distance between
/// the two contracts is spelled where the code chooses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VerifiedContract {
    /// The bytes are verified -- SHA-256 and length -- **before** the
    /// first one is handed out. The only contract client content may
    /// travel under.
    #[default]
    Strict,
    /// The bytes go out while a hash runs, and the transfer is cut if the
    /// verdict fails. A **different** contract for already trusted
    /// traffic; disabled at birth, and never a fallback of strict.
    TrustedStreaming,
}

impl VerifiedContract {
    /// Whether the platform enables this contract today.
    pub fn is_enabled(self) -> bool {
        matches!(self, Self::Strict)
    }
}

/// Why a verified read does not serve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifiedReadError {
    /// The store answered with its own verdict: `NotFound`,
    /// `LengthMismatch`, `Corrupted`, `Unavailable` -- all of them taken
    /// **before** any byte is served.
    Store(BlobError),
    /// The source contradicted the length the read declared: its body
    /// does not have the length its metadata names. The read is bounded
    /// by the length it admitted, so the contradiction is taken
    /// mid-flight -- the excess is never held or written -- and the
    /// verdict names the source, not any interval a client asked for.
    LengthContradiction {
        /// The length the read declared and reserved for.
        expected: u64,
        /// The length the source had served when the read stopped.
        found: u64,
    },
    /// The content is larger than the whole declared spool ceiling: the
    /// explicit negative of a strict range (or read) that cannot verify
    /// under the budget. Never a degradation.
    SpoolExceeds,
    /// The spool gate is saturated by other work: the explicit negative,
    /// with the retry hint the budget declared, when it did.
    SpoolSaturated {
        /// Seconds the budget asks the caller to wait, when it says so.
        retry_after_secs: Option<u64>,
    },
    /// The memory gate refused the reserved buffer of the small route.
    BufferExceeds,
    /// The spool file could not be written (a full disk, a vanished
    /// directory): the read fails closed and cleans what it holds.
    SpoolWrite(String),
    /// The different streaming contract was asked for while disabled.
    TrustedStreamingDisabled,
}

impl fmt::Display for VerifiedReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => write!(formatter, "the store refused the read: {error}"),
            Self::LengthContradiction { expected, found } => write!(
                formatter,
                "the source served {found} bytes for the {expected} its \
                 metadata declares: the read holds only what it admitted, \
                 and the contradiction is the verdict"
            ),
            Self::SpoolExceeds => write!(
                formatter,
                "the content does not fit the declared spool ceiling, and a strict \
                 read does not degrade"
            ),
            Self::SpoolSaturated { retry_after_secs } => match retry_after_secs {
                Some(secs) => write!(
                    formatter,
                    "the spool budget is saturated; retry after {secs} seconds"
                ),
                None => write!(formatter, "the spool budget is saturated"),
            },
            Self::BufferExceeds => {
                write!(formatter, "the buffer does not fit the memory gate")
            }
            Self::SpoolWrite(reason) => {
                write!(formatter, "the spool of the verified read failed: {reason}")
            }
            Self::TrustedStreamingDisabled => write!(
                formatter,
                "trusted streaming is a different contract and is disabled: a \
                 stream that hashes as it goes is not a verified read"
            ),
        }
    }
}

impl std::error::Error for VerifiedReadError {}

impl From<BlobError> for VerifiedReadError {
    fn from(error: BlobError) -> Self {
        Self::Store(error)
    }
}

/// The reservation gate of a verified read (HSP-403).
///
/// The data plane owns the joint budget; the hub only asks. A reservation
/// that cannot be made is an explicit refusal, and the refusal is the
/// verdict of the read -- never a reason to read without a bound.
#[async_trait::async_trait]
pub trait VerifiedReadGate: Send + Sync {
    /// Reserves `bytes` of memory before a verified read allocates it, or
    /// refuses. Strict buffers and authenticated fragment evidence, native
    /// transport and blocks draw from this same gate. A block-size limit is
    /// per request, not a global memory reservation: retained frames and the
    /// next block can coexist and must each keep their lease until freed.
    /// Cancellation of a body does not cancel ownership of emitted bytes.
    async fn acquire_buffer(&self, bytes: u64) -> Result<Box<dyn VerifiedLease>, SpoolRefusal>;

    /// Reserves `bytes` of private spool on disk for the large route, or
    /// refuses.
    async fn acquire_spool(&self, bytes: u64) -> Result<Box<dyn VerifiedLease>, SpoolRefusal>;
}

/// Why the gate refused a reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpoolRefusal {
    /// The ask is larger than the whole declared ceiling.
    Exceeds,
    /// The ceiling is momentarily taken by other work; the hint is the
    /// budget's retry advice, when it declares one.
    Saturated {
        /// Seconds to wait, when the budget says so.
        retry_after_secs: Option<u64>,
    },
}

/// The RAII lease of one reservation: it travels with the verified
/// content and dies with it, on normal exit, error, panic or mid-flight
/// cancellation. `Send + Sync` because the verified content rides in a
/// response body, whose streams cross the runtime's workers.
pub trait VerifiedLease: Send + Sync + fmt::Debug {}

/// The facts one strict verification needs: where the reservation is
/// drawn from, where the private spool lives, the size under which the
/// content stays in memory, and the ceiling the read declares.
///
/// The route travels with the verification instead of being captured
/// by it: a store that authenticates its content on its own (see
/// [`VerifiedContentSource`]) receives the route of the reader that
/// asked, so that the reservation is drawn once, by one caller, for
/// one copy of the content.
#[derive(Clone)]
pub struct VerifiedRoute {
    /// The gate the reservation is drawn from. `None` declares the read
    /// unbounded -- the fixture mode, never the deployment mode.
    pub gate: Option<Arc<dyn VerifiedReadGate>>,
    /// The directory where the private spool files are created.
    pub spool_dir: PathBuf,
    /// The largest content served through the reserved buffer of the
    /// small route; above it, the private spool.
    pub small_limit: u64,
    /// The largest content this read may serve, when the caller declares
    /// one. `None` leaves the ceiling to the budget's own.
    pub ceiling: Option<u64>,
}

impl fmt::Debug for VerifiedRoute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VerifiedRoute")
            .field("spool_dir", &self.spool_dir)
            .field("small_limit", &self.small_limit)
            .field("ceiling", &self.ceiling)
            .field("gated", &self.gate.is_some())
            .finish_non_exhaustive()
    }
}

/// The reservation of ONE strict verification, drawn BEFORE the source
/// is asked for a single byte.
///
/// The order is the contract: a budget that cannot take the bytes must
/// refuse **without materializing anything**, so the reservation is
/// drawn from the gate before the session opens. A read that opens the
/// session first and reserves afterwards pays for the whole content
/// before the budget can say no.
///
/// The reservation travels with the content that holds it -- and a share
/// of it travels with every physical write, so a cancelled read cannot
/// free the budget while bytes are still landing on the disk. It dies
/// with the LAST holder of it.
pub struct TheReservation {
    lease: Option<Arc<dyn VerifiedLease>>,
}

impl fmt::Debug for TheReservation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TheReservation")
            .field("reserved", &self.lease.is_some())
            .finish()
    }
}

impl TheReservation {
    /// The reservation of the reserved buffer of the small route.
    ///
    /// A budget that cannot lend the bytes refuses here, before the
    /// source is asked for anything.
    pub async fn of_the_buffer(
        declared: u64,
        route: &VerifiedRoute,
    ) -> Result<Self, VerifiedReadError> {
        let lease = match &route.gate {
            Some(gate) => Some(Arc::from(
                gate.acquire_buffer(declared)
                    .await
                    .map_err(the_refusal_of_buffer)?,
            )),
            None => None,
        };
        Ok(Self { lease })
    }

    /// The reservation of the private spool of the large route.
    ///
    /// A budget that cannot lend the bytes refuses here, before the
    /// source is asked for anything.
    pub async fn of_the_spool(
        declared: u64,
        route: &VerifiedRoute,
    ) -> Result<Self, VerifiedReadError> {
        let lease = match &route.gate {
            Some(gate) => Some(Arc::from(
                gate.acquire_spool(declared)
                    .await
                    .map_err(the_refusal_of_spool)?,
            )),
            None => None,
        };
        Ok(Self { lease })
    }

    /// The share of the reservation that travels with a physical write:
    /// the budget is not free before the bytes are on the disk.
    fn the_share(&self) -> Option<Arc<dyn VerifiedLease>> {
        self.lease.clone()
    }

    /// The reservation itself, for the content that holds it.
    fn into_lease(self) -> Option<Arc<dyn VerifiedLease>> {
        self.lease
    }
}

/// A store that authenticates its content on its own.
///
/// The strict reader asks the store BEFORE it verifies anything itself.
/// A store that can prove its content in ONE pass -- and fall back to
/// another source when the first does not prove itself -- does it under
/// ONE reservation and in ONE private spool, and hands the verified
/// content over ready to serve. The reader then serves it as it is: it
/// does not hash it again and it does not stage it twice.
///
/// The seam exists because the two facts travel together: to fall back
/// before a byte is served, the content has to be staged and proved
/// first, and a staged copy that the outer reader stages again is two
/// copies of the same content and two reservations of the same bytes.
///
/// A store with no such seam is read the ordinary way: the reader
/// opens a session and verifies it.
#[async_trait::async_trait]
pub trait VerifiedContentSource: Send + Sync {
    /// A source-specific serving ceiling decorators must retain on cache hits.
    /// `None` adds no ceiling beyond the caller's route and gate.
    fn the_read_ceiling(&self) -> Option<u64> {
        None
    }

    /// The whole content, authenticated before a byte is handed out.
    ///
    /// The implementation draws at most one reservation of the route's
    /// gate and stages at most one private spool; a source that does
    /// not prove itself is a verdict about the content, and the source
    /// may answer it with another candidate -- never with bytes it did
    /// not prove.
    async fn the_verified_content(
        &self,
        digest: &ContentDigest,
        expected_length: Option<u64>,
        route: &VerifiedRoute,
    ) -> Result<VerifiedContent, VerifiedReadError>;
}

/// A shareable handle of one reservation.
///
/// The bytes of a verified read may outlive the thing that served
/// them: a frame can be cloned by the executor or copied into a
/// connection buffer while the spool it came from is already gone.
/// The handle is how the reservation says so -- it shares the
/// ownership of the reservation, and the reservation dies with the
/// LAST holder of a handle, never before.
#[derive(Clone, Debug)]
pub struct VerifiedLeaseHandle {
    /// Held for its RAII: the reservation dies when the last handle of
    /// it dies, and it holds no readable facts.
    #[allow(dead_code)]
    lease: Arc<dyn VerifiedLease>,
}

impl VerifiedLeaseHandle {
    /// A handle of a reservation the gate lent.
    pub fn of(lease: Box<dyn VerifiedLease>) -> Self {
        Self {
            lease: Arc::from(lease),
        }
    }
}

/// Reserves `bytes` before the allocation that holds them (the
/// per-block discipline of the manifest route): the reservation
/// precedes the allocation, and the lease travels with the allocation
/// it names until its last owner dies.
async fn reserve_buffer(
    gate: Option<&Arc<dyn VerifiedReadGate>>,
    bytes: u64,
) -> Result<Option<VerifiedLeaseHandle>, VerifiedReadError> {
    match gate {
        Some(gate) => gate
            .acquire_buffer(bytes)
            .await
            .map(VerifiedLeaseHandle::of)
            .map(Some)
            .map_err(the_refusal_of_buffer),
        None => Ok(None),
    }
}

/// Runs a NON-CANCELLABLE operation under a lease the operation's
/// output names: the owned task waits for the operation and drops its
/// output BEFORE its lease, so cancelling the caller cannot return the
/// permit while the blocking work -- and the allocation it produced --
/// is still alive. Blocking workers only: a cancellable asynchronous
/// wait (an origin's `next_chunk`) is awaited directly by the caller,
/// so cancelling it returns the session and its reservations at once.
/// Ungated fixture reads keep their path.
async fn with_buffer_lease<T: Send + 'static>(
    lease: Option<VerifiedLeaseHandle>,
    operation: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<T, VerifiedReadError> {
    if lease.is_none() {
        return Ok(operation.await);
    }
    let (outcome, _lease) = tokio::spawn(async move {
        let outcome = operation.await;
        (outcome, lease)
    })
    .await
    .map_err(|error| {
        VerifiedReadError::SpoolWrite(format!("the reserved read task failed: {error}"))
    })?;
    Ok(outcome)
}

// Field order frees the allocation before returning its permits. Bytes
// shares this owner across clones and slices, including frames that
// outlive the serving that read them.
struct ReservedSpoolChunk {
    bytes: Vec<u8>,
    _lease: Option<VerifiedLeaseHandle>,
}

impl AsRef<[u8]> for ReservedSpoolChunk {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// What a verified read hands out: **only verified content**.
pub enum VerifiedContent {
    /// The small route: the bytes the bounded verifying read hashed to
    /// the digest, held in the buffer whose length the read reserved.
    InMemory {
        /// The verified bytes.
        bytes: Vec<u8>,
        /// The buffer reservation; dies with the bytes.
        lease: Box<dyn VerifiedLease>,
        /// The gate an owner-preserving interval draws its own
        /// reservation from; `None` is the unbounded fixture mode.
        gate: Option<Arc<dyn VerifiedReadGate>>,
    },
    /// The large route: the artifact, whole, hashed to its digest while
    /// it streamed once into a private spool file, and served from that
    /// file -- every serving read proves it against the identity of the
    /// descriptor the verification wrote.
    OnSpool(VerifiedSpool),
}

impl fmt::Debug for VerifiedContent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InMemory { bytes, lease, gate } => formatter
                .debug_struct("InMemory")
                .field("bytes_len", &bytes.len())
                .field("lease", lease)
                .field("gated", &gate.is_some())
                .finish_non_exhaustive(),
            Self::OnSpool(spool) => formatter.debug_tuple("OnSpool").field(spool).finish(),
        }
    }
}

impl VerifiedContent {
    /// The length of the verified content.
    pub fn the_length(&self) -> u64 {
        match self {
            Self::InMemory { bytes, .. } => bytes.len() as u64,
            Self::OnSpool(spool) => spool.length,
        }
    }

    /// The bytes of an interval, served **from what is verified**.
    ///
    /// The interval bounds were checked before the content was even
    /// opened; a serving failure of the spool is an I/O verdict of the
    /// private file, not a silent short answer.
    pub async fn the_interval(
        &self,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, VerifiedReadError> {
        let total = self.the_length();
        if offset + length > total {
            return Err(VerifiedReadError::Store(BlobError::LengthMismatch {
                expected: length,
                found: total.saturating_sub(offset),
            }));
        }
        match self {
            Self::InMemory { bytes, .. } => {
                let start = usize::try_from(offset).map_err(|_| {
                    VerifiedReadError::Store(BlobError::LengthMismatch {
                        expected: length,
                        found: total,
                    })
                })?;
                Ok(bytes[start..start + length as usize].to_vec())
            }
            Self::OnSpool(spool) => spool
                .the_interval(offset, length)
                .await
                .map(|bytes| bytes.to_vec()),
        }
    }

    /// The bytes of an interval as a `Bytes` that carries its own
    /// reservation: the same owner-and-permit type a spool serving
    /// hands out, reused so a retained interval -- a promotion into
    /// the cache, a frame outside the serving -- stays covered by a
    /// reservation of exactly its length until its last owner dies.
    /// Unlike [`VerifiedContent::the_interval`], no copy drops the
    /// permit while the bytes live on.
    pub async fn the_interval_bytes(
        &self,
        offset: u64,
        length: u64,
    ) -> Result<bytes::Bytes, VerifiedReadError> {
        if length == 0 {
            return Ok(bytes::Bytes::new());
        }
        let total = self.the_length();
        if offset + length > total {
            return Err(VerifiedReadError::Store(BlobError::LengthMismatch {
                expected: length,
                found: total.saturating_sub(offset),
            }));
        }
        match self {
            Self::InMemory { bytes, gate, .. } => {
                let start = usize::try_from(offset).map_err(|_| {
                    VerifiedReadError::Store(BlobError::LengthMismatch {
                        expected: length,
                        found: total,
                    })
                })?;
                // The copy is reserved for exactly its length before
                // it exists, and the reservation travels inside the
                // returned Bytes.
                let frame_lease = reserve_buffer(gate.as_ref(), length).await?;
                Ok(bytes::Bytes::from_owner(ReservedSpoolChunk {
                    bytes: bytes[start..start + length as usize].to_vec(),
                    _lease: frame_lease,
                }))
            }
            Self::OnSpool(spool) => spool.the_interval(offset, length).await,
        }
    }
}

/// The verified private spool: created for one read, written by the
/// verification, and served **unchanged**.
///
/// The discipline is **identity-proved reopening**: the serving opens
/// the spool **by its private name** on every operation and proves the
/// opened file against the identity -- device, inode, size -- taken from
/// the descriptor the verification wrote, at the handover. A file that
/// is not the verified one is a refusal, never bytes. The name is born
/// with the read, is held by nobody else, and is removed when the read
/// dies -- on any exit, Drop included, which is what a cancellation is.
/// The budget lease dies with the spool; the data dies with the name.
pub struct VerifiedSpool {
    /// The private name of the verified spool file. Born with the read,
    /// known to nobody else, removed when the read dies: the mutable-name
    /// hazard -- another writer changing the bytes behind a path between
    /// the hash and the delivery -- does not exist for a name that only
    /// this read ever holds. Every serving operation proves the identity
    /// of what it opens against the descriptor the verification wrote.
    path: PathBuf,
    /// The identity -- device, inode, size -- of the descriptor the
    /// verification wrote, taken at the handover. The serving compares
    /// it on every open: same file, or refusal.
    identity: SpoolIdentity,
    /// The verified length of the content.
    pub length: u64,
    /// The spool reservation; dies with the spool and with the last
    /// handle of it.
    lease: Arc<dyn VerifiedLease>,
    /// The gate every serving allocation draws its own reservation
    /// from, before it allocates: one reservation per live allocation,
    /// never one reservation shared by every retained frame.
    gate: Option<Arc<dyn VerifiedReadGate>>,
    /// How many descriptors the servings of this spool have opened: a
    /// streaming serving opens ONE proved descriptor for its whole
    /// transfer, so the number measures the reopenings the deliveries
    /// took.
    serving_opens: std::sync::atomic::AtomicU64,
}

impl VerifiedSpool {
    /// The reservation the spool holds, held for its RAII: it dies with
    /// the spool, on any exit.
    pub fn the_reservation(&self) -> &dyn VerifiedLease {
        self.lease.as_ref()
    }

    /// A handle of the reservation this spool holds, shareable with
    /// whoever carries its bytes.
    ///
    /// The bytes of a spooled serving can outlive the spool that served
    /// them: the frame may be cloned or copied into a connection
    /// buffer while the spool is already gone. The handle says so, and
    /// the reservation dies with the LAST holder of it -- the spool
    /// included -- and not before.
    pub fn the_lease_handle(&self) -> VerifiedLeaseHandle {
        VerifiedLeaseHandle {
            lease: Arc::clone(&self.lease),
        }
    }

    /// The verified length of the content the spool holds.
    pub fn the_length(&self) -> u64 {
        self.length
    }

    /// Opens the serving of this spool: ONE descriptor, opened by the
    /// private name and proved against the identity the verification
    /// wrote; from then on every chunk of this serving is read from
    /// that same descriptor -- no per-fragment reopening. An open that
    /// cannot prove the identity is the refusal, never bytes.
    pub async fn the_serving(self) -> Result<VerifiedSpoolServing, VerifiedReadError> {
        let path = self.path.clone();
        let identity = self.identity;
        let file =
            tokio::task::spawn_blocking(move || -> Result<std::fs::File, VerifiedReadError> {
                let file = std::fs::File::open(&path)
                    .map_err(|error| VerifiedReadError::SpoolWrite(error.to_string()))?;
                if !identity.matches(&file) {
                    // The name opened is not the file that was verified: the
                    // strict read refuses instead of guessing.
                    return Err(VerifiedReadError::SpoolWrite(
                        "the verified spool no longer holds the verified file".to_owned(),
                    ));
                }
                Ok(file)
            })
            .await
            .map_err(|error| VerifiedReadError::SpoolWrite(error.to_string()))??;
        self.serving_opens
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let gate = self.gate.clone();
        Ok(VerifiedSpoolServing {
            spool: self,
            file: Some(file),
            gate,
        })
    }
}

impl fmt::Debug for VerifiedSpool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VerifiedSpool")
            .field("length", &self.length)
            .finish_non_exhaustive()
    }
}

impl VerifiedSpool {
    /// The bytes of an interval of the verified spool.
    ///
    /// The read happens on the blocking pool, from a handle the serving
    /// opens **by the private name** and proves against the identity of
    /// the descriptor the verification wrote: same device, same inode,
    /// same size, or the refusal -- never bytes of a file that is not
    /// the one that was hashed.
    pub async fn the_interval(
        &self,
        offset: u64,
        length: u64,
    ) -> Result<bytes::Bytes, VerifiedReadError> {
        if length == 0 {
            return Ok(bytes::Bytes::new());
        }
        // The allocation is reserved BEFORE it exists, for exactly its
        // length -- a large read reserves its large length, never a
        // shared chunk -- and the reservation travels inside the
        // returned Bytes until its last owner dies.
        let frame_lease = reserve_buffer(self.gate.as_ref(), length).await?;
        let path = self.path.clone();
        let identity = self.identity;
        let lease = self.the_lease_handle();
        let outcome = with_buffer_lease(frame_lease.clone(), async move {
            tokio::task::spawn_blocking(move || -> Result<Vec<u8>, VerifiedReadError> {
                let _lease = lease;
                use std::io::{Read, Seek, SeekFrom};
                let mut file = std::fs::File::open(&path)
                    .map_err(|error| VerifiedReadError::SpoolWrite(error.to_string()))?;
                if !identity.matches(&file) {
                    // The name opened is not the file that was verified: the
                    // strict read refuses instead of guessing.
                    return Err(VerifiedReadError::SpoolWrite(
                        "the verified spool no longer holds the verified file".to_owned(),
                    ));
                }
                file.seek(SeekFrom::Start(offset))
                    .map_err(|error| VerifiedReadError::SpoolWrite(error.to_string()))?;
                let mut bytes = vec![0u8; usize::try_from(length).unwrap_or(usize::MAX)];
                let mut filled = 0usize;
                while filled < bytes.len() {
                    let read = file
                        .read(&mut bytes[filled..])
                        .map_err(|error| VerifiedReadError::SpoolWrite(error.to_string()))?;
                    if read == 0 {
                        break;
                    }
                    filled += read;
                }
                if filled != bytes.len() {
                    // The verified file came up short: that is not a short
                    // answer to the client, it is a failure of the serving.
                    return Err(VerifiedReadError::SpoolWrite(format!(
                        "the verified spool served {filled} of {} bytes",
                        bytes.len()
                    )));
                }
                Ok(bytes)
            })
            .await
            .map_err(|error| VerifiedReadError::SpoolWrite(error.to_string()))
        })
        .await?;
        let bytes = outcome??;
        Ok(bytes::Bytes::from_owner(ReservedSpoolChunk {
            bytes,
            _lease: frame_lease,
        }))
    }

    /// One serving chunk of the verified spool, for the streaming
    /// serving: the same identity-checked discipline of
    /// [`VerifiedContent::the_interval`], bounded by
    /// [`SPOOL_CHUNK_BYTES`].
    pub async fn the_chunk(&self, offset: u64) -> Result<bytes::Bytes, VerifiedReadError> {
        let wanted = SPOOL_CHUNK_BYTES.min(self.length.saturating_sub(offset));
        if wanted == 0 {
            return Ok(bytes::Bytes::new());
        }
        self.the_interval(offset, wanted).await
    }

    /// The serving chunk bound of the spool.
    pub fn the_chunk_bytes() -> u64 {
        SPOOL_CHUNK_BYTES
    }

    /// The private name of the spool file, for the diagnostics only:
    /// the serving never trusts it, it **proves** it.
    pub fn the_private_name(&self) -> &Path {
        &self.path
    }
}

impl Drop for VerifiedSpool {
    fn drop(&mut self) {
        // The private name dies with the read: on normal exit, on error,
        // on panic or on cancellation. The data dies with the name.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// One serving pass over the verified spool: ONE descriptor for the
/// whole transfer.
///
/// The descriptor was opened by the spool's private name and proved,
/// once, against the identity the verification wrote -- device, inode,
/// size. With a descriptor held, the serving reads the very file the
/// verification hashed: a swap behind the name cannot touch an open
/// handle, so one proof at open is stronger than a proof per fragment,
/// and no fragment reopens anything. The spool travels inside: the
/// reservation is held for as long as the serving holds frames, and
/// dropping the serving -- completion, error or cancellation -- removes
/// the private file and frees the lease.
pub struct VerifiedSpoolServing {
    spool: VerifiedSpool,
    file: Option<std::fs::File>,
    /// The gate every read of this serving draws its own reservation
    /// from, before it allocates.
    gate: Option<Arc<dyn VerifiedReadGate>>,
}

impl VerifiedSpoolServing {
    /// The bytes of an interval of the verified spool, read from the
    /// ONE descriptor this serving opened: a seek and a bounded read on
    /// the blocking pool, never a reopening, never the executor. A
    /// short read is a failure of the serving, never a short answer.
    pub async fn the_interval(
        &mut self,
        offset: u64,
        length: u64,
    ) -> Result<bytes::Bytes, VerifiedReadError> {
        if length == 0 {
            return Ok(bytes::Bytes::new());
        }
        // The allocation is reserved BEFORE it exists, for exactly its
        // length, and the reservation travels inside the returned
        // Bytes: each retained frame carries its own, so the admission
        // counts the bytes actually retained -- never a number of
        // frames, and never one shared chunk.
        let frame_lease = reserve_buffer(self.gate.as_ref(), length).await?;
        let mut file = self.file.take().ok_or_else(|| {
            VerifiedReadError::SpoolWrite("the serving lost its descriptor".to_owned())
        })?;
        let outcome = with_buffer_lease(frame_lease.clone(), async move {
            tokio::task::spawn_blocking(
                move || -> (std::fs::File, Result<Vec<u8>, VerifiedReadError>) {
                    use std::io::{Read, Seek, SeekFrom};
                    let result = (|| {
                        file.seek(SeekFrom::Start(offset))
                            .map_err(|error| VerifiedReadError::SpoolWrite(error.to_string()))?;
                        let mut bytes = vec![0u8; usize::try_from(length).unwrap_or(usize::MAX)];
                        let mut filled = 0usize;
                        while filled < bytes.len() {
                            let read = file.read(&mut bytes[filled..]).map_err(|error| {
                                VerifiedReadError::SpoolWrite(error.to_string())
                            })?;
                            if read == 0 {
                                break;
                            }
                            filled += read;
                        }
                        if filled != bytes.len() {
                            // The verified file came up short: that is not a
                            // short answer to the client, it is a failure of
                            // the serving.
                            return Err(VerifiedReadError::SpoolWrite(format!(
                                "the verified spool served {filled} of {} bytes",
                                bytes.len()
                            )));
                        }
                        Ok(bytes)
                    })();
                    (file, result)
                },
            )
            .await
            .map_err(|error| VerifiedReadError::SpoolWrite(error.to_string()))
        })
        .await?;
        let (returned, result) = outcome?;
        self.file = Some(returned);
        let bytes = result?;
        Ok(bytes::Bytes::from_owner(ReservedSpoolChunk {
            bytes,
            _lease: frame_lease,
        }))
    }

    /// One serving chunk of the verified spool, bounded by
    /// [`SPOOL_CHUNK_BYTES`], from the descriptor this serving holds.
    pub async fn the_chunk(&mut self, offset: u64) -> Result<bytes::Bytes, VerifiedReadError> {
        let wanted = SPOOL_CHUNK_BYTES.min(self.spool.length.saturating_sub(offset));
        if wanted == 0 {
            return Ok(bytes::Bytes::new());
        }
        self.the_interval(offset, wanted).await
    }

    /// How many descriptors the servings of this spool have opened: a
    /// streaming serving holds one, so the number stays at the openings
    /// the transfers took, never one per fragment.
    pub fn the_serving_opens(&self) -> u64 {
        self.spool
            .serving_opens
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The private name of the spool this serving reads, for the
    /// diagnostics only.
    pub fn the_private_name(&self) -> &Path {
        &self.spool.path
    }
}

impl fmt::Debug for VerifiedSpoolServing {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VerifiedSpoolServing")
            .field("length", &self.spool.length)
            .finish_non_exhaustive()
    }
}

/// The identity of the verified spool file, as the OS sees it.
#[derive(Clone, Copy, Debug)]
struct SpoolIdentity {
    dev: u64,
    ino: u64,
    size: u64,
}

impl SpoolIdentity {
    /// The identity of an open descriptor.
    fn of(file: &std::fs::File) -> Result<Self, VerifiedReadError> {
        use std::os::unix::fs::MetadataExt;
        let metadata = file
            .metadata()
            .map_err(|error| VerifiedReadError::SpoolWrite(error.to_string()))?;
        Ok(Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            size: metadata.len(),
        })
    }

    /// Whether an opened descriptor is still the verified file: same
    /// device, same inode, same size.
    fn matches(&self, file: &std::fs::File) -> bool {
        use std::os::unix::fs::MetadataExt;
        match file.metadata() {
            Ok(metadata) => {
                metadata.dev() == self.dev
                    && metadata.ino() == self.ino
                    && metadata.len() == self.size
            }
            Err(_) => false,
        }
    }
}

/// The strict verification of an OPENED session, over the reserved
/// buffer of the small route.
///
/// The session is already open: the caller has chosen the source and
/// settled the facts a session fixes at open. This function owns the
/// verification itself -- the reservation, the incremental digest and
/// the bounds -- so that every strict read of the platform hashes the
/// same way, whichever store opened the session.
///
/// The bounds are checked where they can be checked cheaply:
///
/// - the **chunk** is bounded at receipt, before it is copied into the
///   buffer: a source that breaks the transport's contract is refused
///   before its bytes cost anything here;
/// - the **declared length** is checked while the bytes pass, so a
///   source that serves more than it declared is stopped before the
///   excess is held;
/// - the **ceiling** of the route, when there is one, is checked before
///   anything is staged: a content that does not fit is refused as a
///   capacity limit, never staged and never hashed.
///
/// The reservation is NOT drawn here: it is drawn by the caller, before
/// the session was opened, so that a budget that cannot lend the bytes
/// refuses without materializing anything.
pub async fn the_buffered_content(
    mut session: Box<dyn BlobReadSession>,
    digest: &ContentDigest,
    declared: u64,
    route: &VerifiedRoute,
    reservation: TheReservation,
) -> Result<VerifiedContent, VerifiedReadError> {
    if let Some(ceiling) = route.ceiling
        && declared > ceiling
    {
        return Err(VerifiedReadError::SpoolExceeds);
    }
    let capacity = usize::try_from(declared).map_err(|_| VerifiedReadError::BufferExceeds)?;
    let mut hasher = sha2::Sha256::new();
    let mut bytes = Vec::with_capacity(capacity);
    loop {
        match session.next_chunk().await {
            Ok(Some(chunk)) => {
                if chunk.len() > READ_CHUNK_CEILING_BYTES {
                    // The source broke the transport's contract: the
                    // chunk is refused before it is copied anywhere.
                    let _ = session.close().await;
                    return Err(VerifiedReadError::Store(BlobError::Unavailable(format!(
                        "the source handed a chunk of {} bytes, above the bound of {}",
                        chunk.len(),
                        READ_CHUNK_CEILING_BYTES
                    ))));
                }
                if bytes.len() as u64 + chunk.len() as u64 > declared {
                    // The source contradicted the length the read
                    // declared: taking this frame would pass the
                    // reservation, so the read stops here and the
                    // excess is never held.
                    let _ = session.close().await;
                    return Err(VerifiedReadError::LengthContradiction {
                        expected: declared,
                        found: bytes.len() as u64 + chunk.len() as u64,
                    });
                }
                hasher.update(&chunk);
                bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(error) => {
                let _ = session.close().await;
                return Err(VerifiedReadError::Store(error));
            }
        }
    }
    // A source that ran out short also contradicted the declared
    // length: what it served is not what its metadata names.
    if (bytes.len() as u64) != declared {
        let _ = session.close().await;
        return Err(VerifiedReadError::LengthContradiction {
            expected: declared,
            found: bytes.len() as u64,
        });
    }
    let found = the_hex_of(&hasher.finalize()[..]);
    if found != digest.value {
        // The verdict failed: the buffer dies with the refusal, and
        // not one byte of it was ever served.
        let _ = session.close().await;
        return Err(VerifiedReadError::Store(BlobError::Corrupted {
            expected: digest.clone(),
            found: ContentDigest::sha256(found),
        }));
    }
    let _ = session.close().await;
    // The lease must outlive the bytes; it travels inside the
    // content. An absent gate is the declared-unbounded fixture mode.
    Ok(VerifiedContent::InMemory {
        bytes,
        lease: Box::new(OwnedLease(reservation.into_lease())),
        gate: route.gate.clone(),
    })
}

/// The strict verification of an OPENED session, over the private spool
/// of the large route.
///
/// The session is already open and the content's length is already
/// declared. The reservation is drawn for that length, the private spool
/// is created for it, and the bytes stream once into the spool while
/// the digest is computed incrementally. The serving then reads the
/// spool, never the source.
///
/// The reservation that guards the disk travels with the writes: a share
/// of it goes into every blocking write, so a cancelled read cannot
/// free the budget while bytes are still landing on the disk. The
/// reservation is released when the LAST share dies, which is after
/// the last write has finished.
///
/// The reservation is NOT drawn here: it is drawn by the caller, before
/// the session was opened, so that a budget that cannot lend the bytes
/// refuses without materializing anything.
pub async fn the_spooled_content(
    mut session: Box<dyn BlobReadSession>,
    digest: &ContentDigest,
    declared: u64,
    route: &VerifiedRoute,
    reservation: TheReservation,
) -> Result<VerifiedContent, VerifiedReadError> {
    if let Some(ceiling) = route.ceiling
        && declared > ceiling
    {
        return Err(VerifiedReadError::SpoolExceeds);
    }
    // The share of the reservation that travels with the writes: the
    // blocking write holds it while it writes, and drops it when the
    // write is done.
    let guarded = reservation.the_share();
    // The transport chunk in flight during the verification: reserved
    // at the transport ceiling before the first chunk is asked for, so
    // every chunk the reader may legally accept -- up to
    // `READ_CHUNK_CEILING_BYTES`, whatever the source's own chunking --
    // is covered while it lives. The wait for a chunk stays in the
    // caller: it is a cancellable asynchronous wait, so cancelling the
    // read returns the session and this reservation at once. Only the
    // blocking spool write below is detached, and it keeps the
    // reservation until its bytes are on the disk. The reservation is
    // released at the handover, where the serving reserves each of its
    // own allocations.
    let transport_lease =
        reserve_buffer(route.gate.as_ref(), READ_CHUNK_CEILING_BYTES as u64).await?;
    let mut guard = SpoolGuard::create(&route.spool_dir).await?;
    let mut hasher = sha2::Sha256::new();
    let mut written: u64 = 0;
    loop {
        let result = session.next_chunk().await;
        match result {
            Ok(Some(chunk)) => {
                if chunk.len() > READ_CHUNK_CEILING_BYTES {
                    // The source broke the transport's contract: the
                    // chunk is refused before it reaches the disk.
                    let _ = session.close().await;
                    return Err(VerifiedReadError::Store(BlobError::Unavailable(format!(
                        "the source handed a chunk of {} bytes, above the bound of {}",
                        chunk.len(),
                        READ_CHUNK_CEILING_BYTES
                    ))));
                }
                if written + chunk.len() as u64 > declared {
                    // The source contradicted the length the read
                    // declared: the reservation names the declared
                    // bytes, so the spool never takes the excess --
                    // the write stops before it, and the verdict
                    // names the contradiction.
                    let _ = session.close().await;
                    return Err(VerifiedReadError::LengthContradiction {
                        expected: declared,
                        found: written + chunk.len() as u64,
                    });
                }
                if let Some(ceiling) = route.ceiling
                    && written + chunk.len() as u64 > ceiling
                {
                    // The content grew past the declared ceiling while
                    // the verdict was being made: the read stops there,
                    // and nothing above the ceiling is judged.
                    let _ = session.close().await;
                    return Err(VerifiedReadError::SpoolExceeds);
                }
                hasher.update(&chunk);
                let chunk_len = chunk.len() as u64;
                let guarded_write = guarded.clone();
                let (returned_guard, write_result) =
                    with_buffer_lease(transport_lease.clone(), async move {
                        let result = guard.write(chunk.clone(), guarded_write).await;
                        (guard, result)
                    })
                    .await?;
                guard = returned_guard;
                if let Err(error) = write_result {
                    // A full disk is a failure of the strict read,
                    // not a short answer: the session closes, the
                    // spool dies with the guard, the lease dies with
                    // the read, and nothing was ever served.
                    let _ = session.close().await;
                    return Err(VerifiedReadError::SpoolWrite(error.to_string()));
                }
                written += chunk_len;
            }
            Ok(None) => break,
            Err(error) => {
                // The transport failed mid-stream: the spool dies
                // with the guard and not one byte was served.
                let _ = session.close().await;
                return Err(VerifiedReadError::Store(error));
            }
        }
    }
    if written != declared {
        // The source ran out short: it contradicted the length its
        // metadata names, and the verdict names the contradiction --
        // never a range verdict for an interval the client asked.
        let _ = session.close().await;
        return Err(VerifiedReadError::LengthContradiction {
            expected: declared,
            found: written,
        });
    }
    let found = the_hex_of(&hasher.finalize()[..]);
    if found != digest.value {
        // The verdict failed: the spool dies -- the file is removed
        // by the guard -- and not one byte of it was ever served.
        let _ = session.close().await;
        return Err(VerifiedReadError::Store(BlobError::Corrupted {
            expected: digest.clone(),
            found: ContentDigest::sha256(found),
        }));
    }
    let _ = session.close().await;
    // The handover: the private name of the verified bytes, and the
    // identity of the descriptor that was hashed. Every serving
    // operation proves the file against that identity.
    let (path, identity) = guard.into_serving_identity()?;
    Ok(VerifiedContent::OnSpool(VerifiedSpool {
        path,
        identity,
        length: declared,
        lease: Arc::new(OwnedLease(reservation.into_lease())),
        gate: route.gate.clone(),
        serving_opens: std::sync::atomic::AtomicU64::new(0),
    }))
}

/// The reader of verified content: the strict route of the data plane.
///
/// Built over one store and one gate; every read is bound to **one**
/// digest, and the whole verification happens before the first serving
/// byte. The spool directory is where the private spool files live; the
/// caller picks it where its budget already counts disk.
#[derive(Clone)]
pub struct VerifiedReader {
    store: Arc<dyn BlobStore>,
    gate: Option<Arc<dyn VerifiedReadGate>>,
    spool_dir: PathBuf,
    /// The largest content served through the small route: at or under
    /// it, the reserved buffer and the store's verifying read; above it,
    /// the private spool.
    small_limit: u64,
}

impl fmt::Debug for VerifiedReader {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VerifiedReader")
            .field("spool_dir", &self.spool_dir)
            .field("small_limit", &self.small_limit)
            .finish_non_exhaustive()
    }
}

impl VerifiedReader {
    /// The strict reader. It is the only constructor of an enabled
    /// contract: anything else is
    /// [`VerifiedReadError::TrustedStreamingDisabled`].
    pub fn strict(
        store: Arc<dyn BlobStore>,
        gate: Option<Arc<dyn VerifiedReadGate>>,
        spool_dir: impl AsRef<Path>,
        small_limit: u64,
    ) -> Self {
        Self {
            store,
            gate,
            spool_dir: spool_dir.as_ref().to_path_buf(),
            small_limit,
        }
    }

    /// The reader of the other contract. It does not exist yet, and the
    /// name keeps the refusal explicit: a caller that wants bytes on the
    /// wire while a hash runs must be told that this is not a verified
    /// read, not be given one that looks like it.
    pub fn trusted_streaming(_store: Arc<dyn BlobStore>) -> Result<Self, VerifiedReadError> {
        Err(VerifiedReadError::TrustedStreamingDisabled)
    }

    /// The contract this reader carries: strict, or nothing.
    pub fn the_contract(&self) -> VerifiedContract {
        VerifiedContract::Strict
    }

    /// The route of this reader: the facts every strict verification of
    /// this read needs, handed to whoever authenticates the content.
    fn the_route(&self) -> VerifiedRoute {
        VerifiedRoute {
            gate: self.gate.clone(),
            spool_dir: self.spool_dir.clone(),
            small_limit: self.small_limit,
            ceiling: None,
        }
    }

    /// The whole content, verified before a byte is handed out.
    ///
    /// A store that authenticates its content on its own is asked first:
    /// it proves the content in one pass, under one reservation and in
    /// one private spool, and the reader serves what it returns without
    /// hashing it again. Any other store is verified here.
    pub async fn the_whole(
        &self,
        digest: &ContentDigest,
        expected_length: Option<u64>,
    ) -> Result<VerifiedContent, VerifiedReadError> {
        self.the_whole_observed(digest, expected_length)
            .await
            .map(|(content, _)| content)
    }

    /// Verifies content and reports the native session's observed origin.
    /// A source with its own verification contract reports unknown.
    pub async fn the_whole_observed(
        &self,
        digest: &ContentDigest,
        expected_length: Option<u64>,
    ) -> Result<(VerifiedContent, crate::blob::ReadOrigin), VerifiedReadError> {
        if let Some(source) = self.store.the_verified_source() {
            return source
                .the_verified_content(digest, expected_length, &self.the_route())
                .await
                .map(|content| (content, crate::blob::ReadOrigin::Unknown));
        }
        let declared = self.the_declared_length(digest, expected_length).await?;
        if declared <= self.small_limit {
            self.the_small(digest, declared).await
        } else {
            self.the_spooled(digest, declared).await
        }
    }

    /// A range of the content, under the same strict promise.
    ///
    /// There is no block manifest to trust, so the whole artifact is
    /// verified first -- the small route with the store's verdict, the
    /// large route into the private spool -- and the interval is carved
    /// afterwards with [`VerifiedContent::the_interval`]. The returned
    /// content is the verified whole; serving an interval of it never
    /// touches the source again. When the artifact does not fit the
    /// declared spool, the answer is the explicit refusal, never a
    /// degraded range.
    pub async fn the_range(
        &self,
        digest: &ContentDigest,
        expected_length: Option<u64>,
        offset: u64,
        length: u64,
    ) -> Result<VerifiedContent, VerifiedReadError> {
        let declared = self.the_declared_length(digest, expected_length).await?;
        // The interval verdict comes first: a range past the content
        // does not exist, whatever the disk may hold.
        if offset + length > declared {
            return Err(VerifiedReadError::Store(BlobError::LengthMismatch {
                expected: length,
                found: declared.saturating_sub(offset),
            }));
        }
        // The whole is verified either way; the budget reservation names
        // the whole, because the whole is what the strict promise has to
        // check before the interval is served.
        self.the_whole(digest, expected_length).await
    }

    /// The declared length: the caller's, or the store's metadata -- the
    /// only fact the store may state without opening a body.
    async fn the_declared_length(
        &self,
        digest: &ContentDigest,
        expected_length: Option<u64>,
    ) -> Result<u64, VerifiedReadError> {
        match expected_length {
            Some(declared) => Ok(declared),
            None => Ok(self.store.length(digest).await?),
        }
    }

    /// The small route: the reservation first, then a **bounded**
    /// verifying read, and only then the bytes.
    ///
    /// The reservation names the declared length, so the read may never
    /// hold more than it admitted: the native session fixes object and
    /// expected length before the first byte, the frames stream into the
    /// reserved buffer while the digest is hashed incrementally, and a
    /// source that would carry the read past the declared length is
    /// refused mid-flight -- the excess is never held.
    ///
    /// The reservation is drawn BEFORE the session opens: a budget that
    /// cannot lend the bytes refuses without asking the source for
    /// anything, and the refusal costs no download.
    async fn the_small(
        &self,
        digest: &ContentDigest,
        declared: u64,
    ) -> Result<(VerifiedContent, crate::blob::ReadOrigin), VerifiedReadError> {
        let route = self.the_route();
        let reservation = TheReservation::of_the_buffer(declared, &route).await?;
        // The verdicts of the session -- existence, expected length --
        // are all taken before the first byte.
        let session = match self
            .store
            .open_read(
                digest,
                ReadRequest {
                    range: None,
                    expected_length: Some(declared),
                },
            )
            .await
        {
            Ok(session) => session,
            Err(error) => return Err(VerifiedReadError::Store(error)),
        };
        let origin = session.read_origin();
        the_buffered_content(session, digest, declared, &route, reservation)
            .await
            .map(|content| (content, origin))
    }

    /// The large route: private spool under the budget, one streaming
    /// pass of the native session, incremental SHA-256, and the serving
    /// from the spool file, identity-proved on every read.
    ///
    /// The reservation is drawn BEFORE the session opens, for the same
    /// reason the small route draws it first: a saturated budget refuses
    /// without paying for a download.
    async fn the_spooled(
        &self,
        digest: &ContentDigest,
        declared: u64,
    ) -> Result<(VerifiedContent, crate::blob::ReadOrigin), VerifiedReadError> {
        let route = self.the_route();
        let reservation = TheReservation::of_the_spool(declared, &route).await?;
        // The verdicts of the session -- existence, expected length --
        // are all taken before the first byte (HSP-401).
        let session = match self
            .store
            .open_read(
                digest,
                ReadRequest {
                    range: None,
                    expected_length: Some(declared),
                },
            )
            .await
        {
            Ok(session) => session,
            Err(error) => return Err(VerifiedReadError::Store(error)),
        };
        let origin = session.read_origin();
        the_spooled_content(session, digest, declared, &route, reservation)
            .await
            .map(|content| (content, origin))
    }
}

/// Why a buffer refusal is its own verdict.
fn the_refusal_of_buffer(refusal: SpoolRefusal) -> VerifiedReadError {
    match refusal {
        SpoolRefusal::Exceeds => VerifiedReadError::BufferExceeds,
        SpoolRefusal::Saturated { retry_after_secs } => {
            VerifiedReadError::SpoolSaturated { retry_after_secs }
        }
    }
}

/// Why a spool refusal is the explicit negative of the strict promise.
fn the_refusal_of_spool(refusal: SpoolRefusal) -> VerifiedReadError {
    match refusal {
        SpoolRefusal::Exceeds => VerifiedReadError::SpoolExceeds,
        SpoolRefusal::Saturated { retry_after_secs } => {
            VerifiedReadError::SpoolSaturated { retry_after_secs }
        }
    }
}

/// The lease inside the content, whatever the gate lent: `None` is the
/// declared-unbounded fixture mode. The field exists for its RAII -- the
/// reservation dies with the content -- and holds no readable facts.
///
/// The reservation is held by an `Arc` so that a share of it can travel
/// with a physical write: the reservation is released when the LAST
/// share dies, which is after the last write has finished.
#[derive(Debug)]
struct OwnedLease(#[allow(dead_code)] Option<Arc<dyn VerifiedLease>>);

impl VerifiedLease for OwnedLease {}

/// The private spool file, from creation to the handover.
///
/// It owns the name for the whole life of the verification: created
/// here, written by the streaming pass, removed when the verification
/// ends -- on any exit, drop included, which is what a cancellation is.
struct SpoolGuard {
    path: Option<PathBuf>,
    file: Option<std::fs::File>,
}

impl SpoolGuard {
    /// Creates the private spool file under `directory`.
    async fn create(directory: &Path) -> Result<Self, VerifiedReadError> {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        // The directory is the caller's private-spool place: created
        // here and narrowed to owner-only (0o700): no group or other
        // bit survives, whatever the umask was.
        std::fs::create_dir_all(directory)
            .map_err(|error| VerifiedReadError::SpoolWrite(error.to_string()))?;
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| VerifiedReadError::SpoolWrite(error.to_string()))?;
        let path = directory.join(format!("verified-{}.spool", new_spool_id()));
        // The create is exclusive (`create_new`) and private to the
        // owner (0o600, umask permitting): nobody can pre-plant the name
        // or read along. One syscall on the caller's thread; the
        // descriptor stays owned by the thread that verifies with it.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|error| VerifiedReadError::SpoolWrite(error.to_string()))?;
        Ok(Self {
            path: Some(path),
            file: Some(file),
        })
    }

    /// Appends one chunk to the spool. The write is bounded -- one
    /// transport chunk of at most [`READ_CHUNK_CEILING_BYTES`] -- and runs on
    /// the blocking pool: the executor never waits on the disk. The
    /// descriptor travels with the guard, the write ends in the page
    /// cache of the local disk with an explicit flush, and the
    /// verification is the only writer.
    ///
    /// The share of the reservation that guards the disk travels INTO
    /// the blocking write: a write that is still landing on the disk
    /// keeps the reservation alive, so a read cancelled with a pending
    /// write cannot free the budget while bytes are still being
    /// written. The share dies with the write; the reservation dies
    /// with the last share.
    async fn write(
        &mut self,
        chunk: bytes::Bytes,
        guard: Option<Arc<dyn VerifiedLease>>,
    ) -> Result<(), std::io::Error> {
        use std::io::Write;
        let mut file = self
            .file
            .take()
            .ok_or_else(|| std::io::Error::other("the spool lost its descriptor"))?;
        let outcome = tokio::task::spawn_blocking(move || {
            let result = file.write_all(&chunk).and_then(|_| file.flush());
            // The share of the reservation dies here, with the write
            // that was still pending: the budget is not free before
            // the bytes are on the disk.
            drop(guard);
            (file, result)
        })
        .await
        .map_err(|error| std::io::Error::other(error.to_string()))?;
        let (returned, result) = outcome;
        self.file = Some(returned);
        result
    }

    /// Hands the spool over to the serving: the private name -- kept
    /// alive for the serving, removed when the serving dies -- and the
    /// identity of the descriptor the verification wrote. Every serving
    /// operation proves the file it reads against that identity.
    fn into_serving_identity(mut self) -> Result<(PathBuf, SpoolIdentity), VerifiedReadError> {
        use std::io::Seek;
        let mut file = self.file.take().ok_or_else(|| {
            VerifiedReadError::SpoolWrite("the spool was handed over twice".to_owned())
        })?;
        // A rewind that fails is not a serving state: the verification
        // ends at the origin or the read dies -- and a read that cannot
        // rewind cannot claim a verified origin.
        file.seek(std::io::SeekFrom::Start(0))
            .map_err(|error| VerifiedReadError::SpoolWrite(error.to_string()))?;
        let identity = SpoolIdentity::of(&file)?;
        let path = self.path.take().ok_or_else(|| {
            VerifiedReadError::SpoolWrite("the spool lost its private name".to_owned())
        })?;
        // The guard drops here with neither file nor path to clean: the
        // name and its removal now belong to the verified spool.
        Ok((path, identity))
    }
}

impl Drop for SpoolGuard {
    fn drop(&mut self) {
        // Cancellation, disk failure, digest mismatch, handover: the
        // guard removes the name only while it still owns it. Past the
        // handover, the removal belongs to the verified spool.
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// The hexadecimal of the bytes.
fn the_hex_of(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    use std::fmt::Write;
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// A unique name for one spool file: process, clock and counter, the
/// same discipline the staging files follow.
fn new_spool_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos:x}-{counter:x}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blob::FileBlobStore;
    use tempfile::TempDir;

    /// The small content: a deterministic pattern comfortably under the
    /// small limit the tests use.
    fn the_small_content() -> Vec<u8> {
        (0u8..=255).cycle().take(4096).collect()
    }

    /// The large content: two chunks plus an odd tail, comfortably above
    /// the small limit.
    fn the_large_content() -> Vec<u8> {
        (0u8..=255)
            .cycle()
            .take(2 * READ_CHUNK_PLUS + 123)
            .collect()
    }

    /// Above `THE_SMALL_BYTES` the large route takes over.
    const THE_SMALL_BYTES: u64 = 64 * 1024;
    const READ_CHUNK_PLUS: usize = 64 * 1024;

    /// Corrupts the stored file preserving its length: the mutation only
    /// the digest sees.
    fn the_same_size_mutation(store: &FileBlobStore, digest: &ContentDigest) {
        let path = store.the_path_of(digest);
        let mut bytes = std::fs::read(&path).expect("the stored blob");
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xff;
        std::fs::write(&path, &bytes).expect("the tampered blob");
    }

    /// Truncates the stored file to half: the rot the catalog ignores.
    fn the_truncation(store: &FileBlobStore, digest: &ContentDigest) {
        let path = store.the_path_of(digest);
        let bytes = std::fs::read(&path).expect("the stored blob");
        std::fs::write(&path, &bytes[..bytes.len() / 2]).expect("the truncated blob");
    }

    /// No private spool file is left behind: the cleanup, counted.
    fn the_spool_dir_is_clean(directory: &Path) {
        let leftovers: Vec<_> = std::fs::read_dir(directory)
            .expect("the spool directory")
            .collect();
        assert!(
            leftovers.is_empty(),
            "a strict read left {} private spool files behind",
            leftovers.len()
        );
    }

    /// The gate double: counts reservations out and in, and can be told
    /// to refuse.
    #[derive(Default)]
    struct TheGate {
        max_spool: Option<u64>,
        saturated: bool,
        leases_out: std::sync::atomic::AtomicU64,
        leases_died: Arc<std::sync::atomic::AtomicU64>,
    }

    /// The lease of the double: dies loudly.
    #[derive(Debug)]
    struct TheLease(Arc<std::sync::atomic::AtomicU64>);

    impl VerifiedLease for TheLease {}

    impl Drop for TheLease {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    use std::sync::atomic::Ordering;

    #[async_trait::async_trait]
    impl VerifiedReadGate for TheGate {
        async fn acquire_buffer(&self, bytes: u64) -> Result<Box<dyn VerifiedLease>, SpoolRefusal> {
            self.acquire_spool(bytes).await
        }

        async fn acquire_spool(&self, bytes: u64) -> Result<Box<dyn VerifiedLease>, SpoolRefusal> {
            if let Some(max) = self.max_spool
                && bytes > max
            {
                return Err(SpoolRefusal::Exceeds);
            }
            if self.saturated {
                return Err(SpoolRefusal::Saturated {
                    retry_after_secs: Some(7),
                });
            }
            self.leases_out.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(TheLease(Arc::clone(&self.leases_died))))
        }
    }

    // ───────────────────── the strict verdicts (VERDE) ─────────────────────

    /// AC#1, small route: a same-size mutation is a `Corrupted` refusal,
    /// zero bytes out.
    #[tokio::test]
    async fn a_same_size_mutation_delivers_no_bytes_strict_small() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the store");
        let content = the_small_content();
        let digest = store.put(&content).await.expect("stored");
        the_same_size_mutation(&store, &digest);

        let spool = TempDir::new().expect("the spool directory");
        let reader = VerifiedReader::strict(Arc::new(store), None, spool.path(), THE_SMALL_BYTES);
        let answer = reader.the_whole(&digest, Some(content.len() as u64)).await;
        match answer {
            Err(VerifiedReadError::Store(BlobError::Corrupted { expected, .. })) => {
                assert_eq!(expected.value, digest.value, "the refusal names the digest");
            }
            other => panic!("the mutation must be a Corrupted refusal, got {other:?}"),
        }
        the_spool_dir_is_clean(spool.path());
    }

    /// AC#1, large route: a same-size mutation under strict spool
    /// verification is a `Corrupted` refusal, and the private spool dies
    /// unopened.
    #[tokio::test]
    async fn a_same_size_mutation_delivers_no_bytes_strict_spool() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the store");
        let content = the_large_content();
        let digest = store.put(&content).await.expect("stored");
        the_same_size_mutation(&store, &digest);

        let spool = TempDir::new().expect("the spool directory");
        let gate = Arc::new(TheGate::default());
        let reader = VerifiedReader::strict(
            Arc::new(store),
            Some(Arc::clone(&gate) as Arc<dyn VerifiedReadGate>),
            spool.path(),
            THE_SMALL_BYTES,
        );
        let answer = reader.the_whole(&digest, Some(content.len() as u64)).await;
        assert!(
            matches!(
                answer,
                Err(VerifiedReadError::Store(BlobError::Corrupted { .. }))
            ),
            "the mutated large object must be refused before a byte is served"
        );
        assert_eq!(
            gate.leases_died.load(Ordering::SeqCst),
            gate.leases_out.load(Ordering::SeqCst),
            "the spool lease and the verification transport lease died \
             with the refused read"
        );
        the_spool_dir_is_clean(spool.path());
    }

    /// AC#1: a truncated source disagrees with the declared length at
    /// open, before the first byte.
    #[tokio::test]
    async fn a_truncated_source_is_refused_before_any_byte() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the store");
        let content = the_large_content();
        let digest = store.put(&content).await.expect("stored");
        the_truncation(&store, &digest);

        let spool = TempDir::new().expect("the spool directory");
        let reader = VerifiedReader::strict(Arc::new(store), None, spool.path(), THE_SMALL_BYTES);
        let answer = reader.the_whole(&digest, Some(content.len() as u64)).await;
        assert!(
            matches!(
                answer,
                Err(VerifiedReadError::Store(BlobError::LengthMismatch { .. }))
            ),
            "the truncation must be a length refusal at open"
        );
        the_spool_dir_is_clean(spool.path());
    }

    /// AC#1: a strict range of a healthy large object verifies the whole
    /// and serves exactly the asked window from the verified spool.
    #[tokio::test]
    async fn a_strict_range_serves_the_window_of_the_verified_whole() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the store");
        let content = the_large_content();
        let digest = store.put(&content).await.expect("stored");

        let spool = TempDir::new().expect("the spool directory");
        let reader = VerifiedReader::strict(Arc::new(store), None, spool.path(), THE_SMALL_BYTES);
        let content = reader
            .the_range(&digest, Some(content.len() as u64), 1000, 5000)
            .await
            .expect("the verified range");
        let window = content
            .the_interval(1000, 5000)
            .await
            .expect("the interval");
        let expected: Vec<u8> = the_large_content()[1000..6000].to_vec();
        assert_eq!(window, expected, "the window is exactly what was asked");
        // The whole was verified: the served content carries the full
        // length, and its bytes hash to the digest.
        assert_eq!(content.the_length(), the_large_content().len() as u64);
        // The verified spool holds its private name only while it lives:
        // the read ends, the name goes.
        drop(content);
        the_spool_dir_is_clean(spool.path());
    }

    /// AC#1, Range included: a corrupted object answers a strict range
    /// with the refusal, never with bytes -- and the spool dies.
    #[tokio::test]
    async fn a_strict_range_over_corruption_refuses_without_bytes() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the store");
        let content = the_large_content();
        let digest = store.put(&content).await.expect("stored");
        the_same_size_mutation(&store, &digest);

        let spool = TempDir::new().expect("the spool directory");
        let reader = VerifiedReader::strict(Arc::new(store), None, spool.path(), THE_SMALL_BYTES);
        let answer = reader
            .the_range(&digest, Some(content.len() as u64), 1000, 5000)
            .await;
        assert!(
            matches!(
                answer,
                Err(VerifiedReadError::Store(BlobError::Corrupted { .. }))
            ),
            "STRICT LEAK: a range over a corrupted object was not refused"
        );
        the_spool_dir_is_clean(spool.path());
    }

    /// AC#2: the spool budget is the explicit negative -- an artifact
    /// past the ceiling is `SpoolExceeds`, never a degraded read.
    #[tokio::test]
    async fn an_artifact_past_the_spool_ceiling_is_an_explicit_refusal() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the store");
        let content = the_large_content();
        let digest = store.put(&content).await.expect("stored");

        let spool = TempDir::new().expect("the spool directory");
        let gate = Arc::new(TheGate {
            max_spool: Some(1024),
            ..TheGate::default()
        });
        let reader = VerifiedReader::strict(
            Arc::new(store),
            Some(Arc::clone(&gate) as Arc<dyn VerifiedReadGate>),
            spool.path(),
            THE_SMALL_BYTES,
        );
        let answer = reader.the_whole(&digest, Some(content.len() as u64)).await;
        assert!(
            matches!(answer, Err(VerifiedReadError::SpoolExceeds)),
            "the explicit negative, not a degradation: {answer:?}"
        );
        the_spool_dir_is_clean(spool.path());
    }

    /// AC#2: a saturated spool gate is the explicit saturated verdict,
    /// with the budget's retry hint.
    #[tokio::test]
    async fn a_saturated_spool_gate_is_an_explicit_saturation() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the store");
        let content = the_large_content();
        let digest = store.put(&content).await.expect("stored");

        let spool = TempDir::new().expect("the spool directory");
        let gate = Arc::new(TheGate {
            saturated: true,
            ..TheGate::default()
        });
        let reader = VerifiedReader::strict(
            Arc::new(store),
            Some(Arc::clone(&gate) as Arc<dyn VerifiedReadGate>),
            spool.path(),
            THE_SMALL_BYTES,
        );
        let answer = reader.the_whole(&digest, Some(content.len() as u64)).await;
        assert_eq!(
            answer.err(),
            Some(VerifiedReadError::SpoolSaturated {
                retry_after_secs: Some(7)
            })
        );
    }

    /// AC#2: the small route reserves the buffer and the lease travels
    /// with the verified bytes, dying with them.
    #[tokio::test]
    async fn the_small_route_serves_verified_bytes_under_a_lease() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the store");
        let content = the_small_content();
        let digest = store.put(&content).await.expect("stored");

        let spool = TempDir::new().expect("the spool directory");
        let gate = Arc::new(TheGate::default());
        let reader = VerifiedReader::strict(
            Arc::new(store),
            Some(Arc::clone(&gate) as Arc<dyn VerifiedReadGate>),
            spool.path(),
            THE_SMALL_BYTES,
        );
        let content = reader
            .the_whole(&digest, Some(content.len() as u64))
            .await
            .expect("the verified content");
        assert_eq!(content.the_length() as usize, the_small_content().len());
        let bytes = content.the_interval(0, 16).await.expect("the interval");
        assert_eq!(&bytes[..], &the_small_content()[..16]);
        assert_eq!(
            gate.leases_out.load(Ordering::SeqCst),
            1,
            "the buffer was reserved through the gate"
        );
        drop(content);
        assert_eq!(
            gate.leases_died.load(Ordering::SeqCst),
            1,
            "the buffer lease died with the bytes"
        );
    }

    /// AC#2: a mid-stream transport failure fails closed, closes and
    /// cleans only its own resources.
    #[tokio::test]
    async fn a_transport_failure_mid_stream_fails_closed_and_cleans() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the store");
        let content = the_large_content();
        let digest = store.put(&content).await.expect("stored");
        // The source is truncated **after** the session would have opened:
        // the reader opens first, the disk rots mid-stream, the session
        // answers short. The strict read turns it into a refusal and
        // cleans the spool.
        the_truncation(&store, &digest);

        let spool = TempDir::new().expect("the spool directory");
        let gate = Arc::new(TheGate::default());
        let reader = VerifiedReader::strict(
            Arc::new(store),
            Some(Arc::clone(&gate) as Arc<dyn VerifiedReadGate>),
            spool.path(),
            THE_SMALL_BYTES,
        );
        // Without a declared length the reader takes the store metadata,
        // which now agrees with the truncated file: the session opens,
        // the truncated stream is hashed whole, and the digest verdict
        // -- the digest names the FULL content -- fails as `Corrupted`
        // before a byte is served. With the declared length the verdict
        // is at open, `LengthMismatch`. Both are closed refusals.
        let answer = reader.the_whole(&digest, None).await;
        assert!(
            matches!(
                answer,
                Err(VerifiedReadError::Store(BlobError::Corrupted { .. }))
            ),
            "the truncated stream fails the digest verdict: {answer:?}"
        );
        let answer = reader
            .the_whole(&digest, Some(the_large_content().len() as u64))
            .await;
        assert!(
            matches!(
                answer,
                Err(VerifiedReadError::Store(BlobError::LengthMismatch { .. }))
            ),
            "the declared length refuses the truncated source"
        );
        the_spool_dir_is_clean(spool.path());
        assert_eq!(
            gate.leases_died.load(Ordering::SeqCst),
            gate.leases_out.load(Ordering::SeqCst),
            "every reservation the reads took came back"
        );
    }

    /// AC#2: a spool that cannot be written -- the directory is gone, or
    /// the name cannot be created -- is a closed failure with the lease
    /// returned.
    #[tokio::test]
    async fn a_spool_that_cannot_be_written_fails_closed() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the store");
        let content = the_large_content();
        let digest = store.put(&content).await.expect("stored");

        // A regular file in place of the spool directory: the create of
        // the private spool fails with the I/O verdict.
        let not_a_directory = TempDir::new().expect("the temporal directory");
        let blocked = not_a_directory.path().join("a-file");
        std::fs::write(&blocked, b"x").expect("the blocker file");
        let gate = Arc::new(TheGate::default());
        let reader = VerifiedReader::strict(
            Arc::new(store),
            Some(Arc::clone(&gate) as Arc<dyn VerifiedReadGate>),
            &blocked,
            THE_SMALL_BYTES,
        );
        let answer = reader.the_whole(&digest, Some(content.len() as u64)).await;
        assert!(
            matches!(answer, Err(VerifiedReadError::SpoolWrite(_))),
            "the disk verdict is a closed failure: {answer:?}"
        );
        assert_eq!(
            gate.leases_died.load(Ordering::SeqCst),
            gate.leases_out.load(Ordering::SeqCst),
            "the spool lease and the verification transport lease died \
             with the failed read"
        );
    }

    /// AC#2: a read cancelled mid-verification leaves no spool file and
    /// returns its reservation: the cleanup is of its own resources only.
    #[tokio::test]
    async fn a_cancelled_read_leaves_no_spool_and_returns_the_lease() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = Arc::new(FileBlobStore::new(directory.path()).expect("the store"));
        let content = the_large_content();
        let digest = store.put(&content).await.expect("stored");

        let spool = TempDir::new().expect("the spool directory");
        let gate = Arc::new(TheGate::default());
        let reader = VerifiedReader::strict(
            Arc::clone(&store) as Arc<dyn BlobStore>,
            Some(Arc::clone(&gate) as Arc<dyn VerifiedReadGate>),
            spool.path(),
            THE_SMALL_BYTES,
        );
        // The read runs until the reservation is out and the spool file
        // exists, and then the future is dropped: the cancellation.
        let task = tokio::spawn({
            let digest = digest.clone();
            let declared = content.len() as u64;
            async move { reader.the_whole(&digest, Some(declared)).await }
        });
        let spool_dir = spool.path().to_path_buf();
        let mut waited = 0;
        while waited < 500 {
            let files = std::fs::read_dir(&spool_dir)
                .map(|entries| entries.count())
                .unwrap_or(0);
            if gate.leases_out.load(Ordering::SeqCst) >= 1 && files >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            waited += 1;
        }
        assert!(
            gate.leases_out.load(Ordering::SeqCst) >= 1,
            "the read took its reservation before the cancellation"
        );
        task.abort();
        let _ = task.await;
        // The cancellation: the guard drops, the file dies, the lease
        // dies. Nothing of the read survives it.
        let mut waited = 0;
        while waited < 500 {
            let files = std::fs::read_dir(&spool_dir)
                .map(|entries| entries.count())
                .unwrap_or(0);
            if files == 0
                && gate.leases_died.load(Ordering::SeqCst) == gate.leases_out.load(Ordering::SeqCst)
                && gate.leases_out.load(Ordering::SeqCst) >= 1
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            waited += 1;
        }
        the_spool_dir_is_clean(&spool_dir);
        assert_eq!(
            gate.leases_died.load(Ordering::SeqCst),
            gate.leases_out.load(Ordering::SeqCst),
            "every reservation came back with the cancellation, once \
             the owned read work had finished"
        );
    }

    /// The different contract is disabled at birth: the refusal names
    /// the distance between the contracts.
    #[tokio::test]
    async fn trusted_streaming_is_disabled_at_birth() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = Arc::new(FileBlobStore::new(directory.path()).expect("the store"));
        let answer = VerifiedReader::trusted_streaming(store);
        assert_eq!(
            answer.err(),
            Some(VerifiedReadError::TrustedStreamingDisabled),
            "the other contract is a refusal, not a mode"
        );
        assert!(VerifiedContract::Strict.is_enabled());
        assert!(!VerifiedContract::TrustedStreaming.is_enabled());
        assert_eq!(VerifiedContract::default(), VerifiedContract::Strict);
    }

    /// The private spool is born private: exclusive create, owner-only
    /// mode on the file (0o600, umask permitting) and on the directory
    /// (0o700): no group or other bit survives, so nobody can read along
    /// or pre-plant the name.
    #[tokio::test]
    async fn the_private_spool_is_born_private() {
        use std::os::unix::fs::PermissionsExt;
        let directory = TempDir::new().expect("the temporal directory");
        let mut guard = SpoolGuard::create(directory.path())
            .await
            .expect("the spool");
        guard
            .write(bytes::Bytes::from_static(b"private bytes"), None)
            .await
            .expect("the chunk");
        let path = guard
            .path
            .clone()
            .expect("the guard holds the name while it verifies");
        let file_mode = std::fs::metadata(&path)
            .expect("the spool file")
            .permissions()
            .mode();
        assert_eq!(
            file_mode & 0o077,
            0,
            "the spool file carries no group or other permission: {file_mode:o}"
        );
        let dir_mode = std::fs::metadata(directory.path())
            .expect("the spool directory")
            .permissions()
            .mode();
        assert_eq!(
            dir_mode & 0o077,
            0,
            "the spool directory carries no group or other permission: {dir_mode:o}"
        );
    }

    /// The strict range checks its bounds before any reading: an
    /// interval past the content does not exist.
    #[tokio::test]
    async fn a_range_past_the_content_is_refused_before_any_byte() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the store");
        let content = the_small_content();
        let digest = store.put(&content).await.expect("stored");

        let spool = TempDir::new().expect("the spool directory");
        let reader = VerifiedReader::strict(Arc::new(store), None, spool.path(), THE_SMALL_BYTES);
        let answer = reader
            .the_range(
                &digest,
                Some(content.len() as u64),
                0,
                content.len() as u64 + 1,
            )
            .await;
        assert!(
            matches!(
                answer,
                Err(VerifiedReadError::Store(BlobError::LengthMismatch { .. }))
            ),
            "a range past the content is a length refusal: {answer:?}"
        );
    }

    /// HSP-496 byte-counting gate double: every lease names its bytes,
    /// and the counter is the sum of the bytes of the live leases.
    struct ByteGate {
        used: Arc<std::sync::atomic::AtomicU64>,
        ceiling: Option<u64>,
    }

    #[derive(Debug)]
    struct ByteLease {
        bytes: u64,
        used: Arc<std::sync::atomic::AtomicU64>,
    }

    impl VerifiedLease for ByteLease {}

    impl Drop for ByteLease {
        fn drop(&mut self) {
            self.used.fetch_sub(self.bytes, Ordering::SeqCst);
        }
    }

    impl ByteGate {
        fn the_lease(&self, bytes: u64) -> Result<Box<dyn VerifiedLease>, SpoolRefusal> {
            if let Some(ceiling) = self.ceiling
                && self.used.load(Ordering::SeqCst) + bytes > ceiling
            {
                return Err(SpoolRefusal::Saturated {
                    retry_after_secs: Some(1),
                });
            }
            self.used.fetch_add(bytes, Ordering::SeqCst);
            Ok(Box::new(ByteLease {
                bytes,
                used: Arc::clone(&self.used),
            }))
        }
    }

    #[async_trait::async_trait]
    impl VerifiedReadGate for ByteGate {
        async fn acquire_buffer(&self, bytes: u64) -> Result<Box<dyn VerifiedLease>, SpoolRefusal> {
            self.the_lease(bytes)
        }

        async fn acquire_spool(&self, bytes: u64) -> Result<Box<dyn VerifiedLease>, SpoolRefusal> {
            self.the_lease(bytes)
        }
    }

    /// HSP-496: the byte ledger of a spool serving. Every retained
    /// frame carries a reservation for exactly its own bytes -- a
    /// clone shares the one allocation and its one reservation, a
    /// large read reserves its large length, and dropping owners
    /// returns their bytes one by one. Before the fix this ledger
    /// read reserved=131195 (the spool alone) against 131195 live
    /// frame bytes retained under no reservation at all.
    #[tokio::test]
    async fn retained_spool_frames_each_carry_their_byte_reservation() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the store");
        let content = the_large_content();
        let digest = store.put(&content).await.expect("stored");
        let used = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let gate = Arc::new(ByteGate {
            used: Arc::clone(&used),
            ceiling: None,
        });
        let spool = TempDir::new().expect("the spool directory");
        let reader = VerifiedReader::strict(
            Arc::new(store),
            Some(Arc::clone(&gate) as Arc<dyn VerifiedReadGate>),
            spool.path(),
            THE_SMALL_BYTES,
        );
        let verified = reader
            .the_whole(&digest, Some(content.len() as u64))
            .await
            .expect("the verified spool");
        let VerifiedContent::OnSpool(spool_content) = verified else {
            panic!("the content is above the small limit: the spool carries it");
        };
        let declared = spool_content.the_length();
        // The verification transport lease died at the handover: only
        // the spool reservation the content carries is out.
        assert_eq!(
            used.load(Ordering::SeqCst),
            declared,
            "after verification only the spool reservation is out"
        );

        let mut serving = spool_content.the_serving().await.expect("the serving");
        let frame_one = serving
            .the_interval(0, SPOOL_CHUNK_BYTES)
            .await
            .expect("the first frame");
        assert_eq!(
            used.load(Ordering::SeqCst),
            declared + SPOOL_CHUNK_BYTES,
            "the first retained frame carries its own {SPOOL_CHUNK_BYTES} bytes"
        );
        let frame_two = serving
            .the_interval(
                SPOOL_CHUNK_BYTES,
                SPOOL_CHUNK_BYTES.min(declared - SPOOL_CHUNK_BYTES),
            )
            .await
            .expect("the second frame");
        // A clone shares the allocation: no second reservation.
        let frame_one_clone = frame_one.clone();
        assert_eq!(
            used.load(Ordering::SeqCst),
            declared + frame_one.len() as u64 + frame_two.len() as u64,
            "each retained frame is reserved once, in bytes"
        );
        // A large read reserves its large length, not one chunk.
        let large = serving
            .the_interval(0, 100_000)
            .await
            .expect("the large read");
        assert_eq!(
            used.load(Ordering::SeqCst),
            declared + frame_one.len() as u64 + frame_two.len() as u64 + 100_000,
            "the large read reserves 100000 bytes of its own"
        );
        assert_eq!(&large[..16], &content[..16], "the large read is verified");
        drop(large);
        drop(frame_one_clone);
        drop(frame_one);
        assert_eq!(
            used.load(Ordering::SeqCst),
            declared + frame_two.len() as u64,
            "dropping a frame returns exactly its bytes"
        );
        drop(serving);
        assert_eq!(
            used.load(Ordering::SeqCst),
            frame_two.len() as u64,
            "the spool reservation dies with the serving; the retained \
             frame keeps only its own"
        );
        drop(frame_two);
        assert_eq!(
            used.load(Ordering::SeqCst),
            0,
            "the last owner returns the last reserved byte"
        );
    }

    /// HSP-496: a frame the room cannot hold is the explicit
    /// saturation, and the refused read allocates and reserves
    /// nothing; once a retained frame dies, the same read succeeds.
    #[tokio::test]
    async fn a_spool_frame_past_the_room_is_an_explicit_saturation() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the store");
        let content = the_large_content();
        let declared = content.len() as u64;
        let digest = store.put(&content).await.expect("stored");
        let used = Arc::new(std::sync::atomic::AtomicU64::new(0));
        // Room for the spool, the verification transport reservation
        // (the transport ceiling, HSP-506) and ONE frame.
        let gate = Arc::new(ByteGate {
            used: Arc::clone(&used),
            ceiling: Some(declared + READ_CHUNK_CEILING_BYTES as u64 + SPOOL_CHUNK_BYTES),
        });
        let spool = TempDir::new().expect("the spool directory");
        let reader = VerifiedReader::strict(
            Arc::new(store),
            Some(Arc::clone(&gate) as Arc<dyn VerifiedReadGate>),
            spool.path(),
            THE_SMALL_BYTES,
        );
        let verified = reader
            .the_whole(&digest, Some(declared))
            .await
            .expect("the verified spool");
        let VerifiedContent::OnSpool(spool_content) = verified else {
            panic!("the content is above the small limit: the spool carries it");
        };
        let mut serving = spool_content.the_serving().await.expect("the serving");
        let frame_one = serving
            .the_interval(0, SPOOL_CHUNK_BYTES)
            .await
            .expect("the one frame the room holds");
        assert_eq!(used.load(Ordering::SeqCst), declared + SPOOL_CHUNK_BYTES);
        // HSP-506: the room is counted in bytes against the ceiling --
        // the transport reservation (the ceiling) is what verification
        // peaks at, so a further interval of the ceiling plus one byte
        // is past the room while the first frame lives.
        let refused = serving
            .the_interval(0, READ_CHUNK_CEILING_BYTES as u64 + 1)
            .await;
        assert_eq!(
            refused.err(),
            Some(VerifiedReadError::SpoolSaturated {
                retry_after_secs: Some(1)
            }),
            "a frame past the room is the explicit saturation"
        );
        assert_eq!(
            used.load(Ordering::SeqCst),
            declared + SPOOL_CHUNK_BYTES,
            "the refused read reserved nothing"
        );
        assert_eq!(
            frame_one.len() as u64,
            SPOOL_CHUNK_BYTES,
            "the retained frame is intact"
        );
        drop(frame_one);
        let whole = serving
            .the_interval(0, declared)
            .await
            .expect("the room frees when its owner dies");
        assert_eq!(whole.len() as u64, declared);
    }

    /// HSP-496: cancelling the caller does not return the permit of
    /// work that is still running: the owned task holds it until the
    /// operation ends and its output has died, and only then is the
    /// reservation handed back.
    #[tokio::test]
    async fn cancelling_the_caller_keeps_the_permit_until_the_owned_work_ends() {
        let used = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let gate: Arc<dyn VerifiedReadGate> = Arc::new(ByteGate {
            used: Arc::clone(&used),
            ceiling: None,
        });
        let lease = reserve_buffer(Some(&gate), SPOOL_CHUNK_BYTES)
            .await
            .expect("the chunk reservation");
        assert_eq!(used.load(Ordering::SeqCst), SPOOL_CHUNK_BYTES);

        let entered = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let entered_in_work = Arc::clone(&entered);
        let mut caller = Box::pin(with_buffer_lease(lease, async move {
            entered_in_work.fetch_add(1, Ordering::SeqCst);
            let _ = release_rx.await;
            vec![7u8; 4096]
        }));
        // Drive the caller until the owned work is running and paused.
        let mut waited = 0;
        while entered.load(Ordering::SeqCst) == 0 && waited < 500 {
            let _ = tokio::time::timeout(std::time::Duration::from_millis(2), &mut caller).await;
            waited += 1;
        }
        assert_eq!(
            entered.load(Ordering::SeqCst),
            1,
            "the owned work is running"
        );
        drop(caller);
        assert_eq!(
            used.load(Ordering::SeqCst),
            SPOOL_CHUNK_BYTES,
            "cancellation must not return the permit while the owned \
             read is still active"
        );
        let _ = release_tx.send(());
        let mut waited = 0;
        while used.load(Ordering::SeqCst) != 0 && waited < 500 {
            tokio::task::yield_now().await;
            waited += 1;
        }
        assert_eq!(
            used.load(Ordering::SeqCst),
            0,
            "when the last owner disappears, the permit comes back"
        );
    }

    // ── HSP-506 ledger: entry, promotion and cancellation ─────────────

    /// HSP-506 ledger gate: buffer and spool reservations counted in
    /// bytes, separately, so the transport coverage at entry is visible.
    struct LedgerGate {
        buffer_used: Arc<std::sync::atomic::AtomicU64>,
        spool_used: Arc<std::sync::atomic::AtomicU64>,
    }

    #[derive(Debug)]
    struct LedgerLease {
        bytes: u64,
        used: Arc<std::sync::atomic::AtomicU64>,
    }

    impl VerifiedLease for LedgerLease {}

    impl Drop for LedgerLease {
        fn drop(&mut self) {
            self.used.fetch_sub(self.bytes, Ordering::SeqCst);
        }
    }

    impl LedgerGate {
        fn the_lease(
            used: &Arc<std::sync::atomic::AtomicU64>,
            bytes: u64,
        ) -> Box<dyn VerifiedLease> {
            used.fetch_add(bytes, Ordering::SeqCst);
            Box::new(LedgerLease {
                bytes,
                used: Arc::clone(used),
            })
        }
    }

    #[async_trait::async_trait]
    impl VerifiedReadGate for LedgerGate {
        async fn acquire_buffer(&self, bytes: u64) -> Result<Box<dyn VerifiedLease>, SpoolRefusal> {
            Ok(Self::the_lease(&self.buffer_used, bytes))
        }

        async fn acquire_spool(&self, bytes: u64) -> Result<Box<dyn VerifiedLease>, SpoolRefusal> {
            Ok(Self::the_lease(&self.spool_used, bytes))
        }
    }

    /// A session delivering preset chunks; on the first chunk it
    /// snapshots the gate's live buffer bytes, the coverage at entry.
    struct ChunkSession {
        info: crate::blob::ReadSessionInfo,
        chunks: std::collections::VecDeque<bytes::Bytes>,
        emitted: u64,
        buffer_used: Arc<std::sync::atomic::AtomicU64>,
        snapshot: Arc<std::sync::atomic::AtomicU64>,
        snapped: bool,
    }

    #[async_trait::async_trait]
    impl BlobReadSession for ChunkSession {
        fn the_info(&self) -> &crate::blob::ReadSessionInfo {
            &self.info
        }

        async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>, BlobError> {
            if !self.snapped {
                self.snapped = true;
                self.snapshot
                    .store(self.buffer_used.load(Ordering::SeqCst), Ordering::SeqCst);
            }
            let Some(chunk) = self.chunks.pop_front() else {
                return Ok(None);
            };
            self.emitted += chunk.len() as u64;
            Ok(Some(chunk))
        }

        fn bytes_read(&self) -> u64 {
            self.emitted
        }

        async fn close(&mut self) -> Result<(), BlobError> {
            self.chunks.clear();
            Ok(())
        }
    }

    /// HSP-506 (a): a legal chunk larger than the typical chunk is
    /// covered by the transport reservation before it is accepted.
    #[tokio::test]
    async fn a_large_transport_chunk_is_covered_before_it_is_accepted() {
        let content = vec![7u8; 300_000];
        let digest = ContentDigest::of_bytes(&content);
        let buffer_used = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let spool_used = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let snapshot = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let gate: Arc<dyn VerifiedReadGate> = Arc::new(LedgerGate {
            buffer_used: Arc::clone(&buffer_used),
            spool_used: Arc::clone(&spool_used),
        });
        let spool_dir = TempDir::new().expect("the spool directory");
        let route = VerifiedRoute {
            gate: Some(gate),
            spool_dir: spool_dir.path().to_path_buf(),
            small_limit: THE_SMALL_BYTES,
            ceiling: None,
        };
        let declared = content.len() as u64;
        let reservation = TheReservation::of_the_spool(declared, &route)
            .await
            .expect("the spool reservation");
        let session = ChunkSession {
            info: crate::blob::ReadSessionInfo {
                digest: digest.clone(),
                total_length: declared,
                offset: 0,
                length: declared,
            },
            chunks: std::collections::VecDeque::from([bytes::Bytes::from(content.clone())]),
            emitted: 0,
            buffer_used: Arc::clone(&buffer_used),
            snapshot: Arc::clone(&snapshot),
            snapped: false,
        };
        let verified =
            the_spooled_content(Box::new(session), &digest, declared, &route, reservation)
                .await
                .expect("the verified spool");
        assert_eq!(verified.the_length(), declared);
        assert!(
            snapshot.load(Ordering::SeqCst) >= declared,
            "at entry the buffer reservation ({}) must cover the \
             transport chunk ({declared})",
            snapshot.load(Ordering::SeqCst)
        );
        assert_eq!(
            buffer_used.load(Ordering::SeqCst),
            0,
            "the transport reservation died at the handover"
        );
        drop(verified);
        the_spool_dir_is_clean(spool_dir.path());
    }

    /// A session whose first chunk never arrives; its drop is recorded.
    struct StallSession {
        info: crate::blob::ReadSessionInfo,
        entered: Arc<std::sync::atomic::AtomicU64>,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Drop for StallSession {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl BlobReadSession for StallSession {
        fn the_info(&self) -> &crate::blob::ReadSessionInfo {
            &self.info
        }

        async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>, BlobError> {
            self.entered.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<()>().await;
            unreachable!("the stalled origin never answers")
        }

        fn bytes_read(&self) -> u64 {
            0
        }

        async fn close(&mut self) -> Result<(), BlobError> {
            Ok(())
        }
    }

    /// HSP-506 (d): cancelling the wait for a chunk returns the session
    /// and every reservation; no detached work outlives the caller.
    #[tokio::test]
    async fn cancelling_the_origin_wait_returns_session_and_reservation() {
        let content = vec![9u8; 200_000];
        let digest = ContentDigest::of_bytes(&content);
        let buffer_used = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let spool_used = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let entered = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate: Arc<dyn VerifiedReadGate> = Arc::new(LedgerGate {
            buffer_used: Arc::clone(&buffer_used),
            spool_used: Arc::clone(&spool_used),
        });
        let spool_dir = TempDir::new().expect("the spool directory");
        let route = VerifiedRoute {
            gate: Some(gate),
            spool_dir: spool_dir.path().to_path_buf(),
            small_limit: THE_SMALL_BYTES,
            ceiling: None,
        };
        let declared = content.len() as u64;
        let reservation = TheReservation::of_the_spool(declared, &route)
            .await
            .expect("the spool reservation");
        let session = StallSession {
            info: crate::blob::ReadSessionInfo {
                digest: digest.clone(),
                total_length: declared,
                offset: 0,
                length: declared,
            },
            entered: Arc::clone(&entered),
            dropped: Arc::clone(&dropped),
        };
        let task = tokio::spawn(async move {
            the_spooled_content(Box::new(session), &digest, declared, &route, reservation).await
        });
        let mut waited = 0;
        while entered.load(Ordering::SeqCst) == 0 && waited < 500 {
            tokio::task::yield_now().await;
            waited += 1;
        }
        assert_eq!(
            entered.load(Ordering::SeqCst),
            1,
            "the origin wait is running"
        );
        task.abort();
        let mut waited = 0;
        while !dropped.load(Ordering::SeqCst) && waited < 500 {
            tokio::task::yield_now().await;
            waited += 1;
        }
        assert!(
            dropped.load(Ordering::SeqCst),
            "cancelling the origin wait returns its session"
        );
        assert_eq!(
            buffer_used.load(Ordering::SeqCst),
            0,
            "the transport reservation came back with the cancelled wait"
        );
        assert_eq!(
            spool_used.load(Ordering::SeqCst),
            0,
            "the spool reservation came back with the cancelled wait"
        );
        the_spool_dir_is_clean(spool_dir.path());
    }

    /// HSP-506 (b): a retained interval handed out as `Bytes` keeps
    /// its reservation -- the owner-and-permit type of a spool frame,
    /// reused by a promotion into the cache -- until its last owner
    /// dies. The `Vec` of `the_interval` dropped that permit while
    /// the copy lived (ledger before: 131195 reserved against the
    /// retained copy; after: the copy's bytes are counted).
    #[tokio::test]
    async fn a_retained_interval_stays_covered_by_its_reservation() {
        let directory = TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the store");
        let content = the_large_content();
        let declared = content.len() as u64;
        let digest = store.put(&content).await.expect("stored");
        let used = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let gate = Arc::new(ByteGate {
            used: Arc::clone(&used),
            ceiling: None,
        });
        let spool = TempDir::new().expect("the spool directory");
        let reader = VerifiedReader::strict(
            Arc::new(store),
            Some(Arc::clone(&gate) as Arc<dyn VerifiedReadGate>),
            spool.path(),
            THE_SMALL_BYTES,
        );
        let verified = reader
            .the_whole(&digest, Some(declared))
            .await
            .expect("the verified spool");
        let retained = verified
            .the_interval_bytes(0, SPOOL_CHUNK_BYTES)
            .await
            .expect("the retained interval");
        assert_eq!(
            used.load(Ordering::SeqCst),
            declared + SPOOL_CHUNK_BYTES,
            "the retained interval bytes are covered while they live"
        );
        drop(retained);
        drop(verified);
        assert_eq!(used.load(Ordering::SeqCst), 0);
    }
}
