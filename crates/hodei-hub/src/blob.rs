//! The content store by its digest: the CAS.
//!
//! Starting with M9 Hodei **owns the bytes**, and the first property of a
//! store that owns them is that **the same content is not stored twice**:
//! the identity of the content is its digest, and the digest is what
//! is stored.
//!
//! And the second is that what comes out by the digest is **exactly** what
//! went in: on read, the digest is recomputed and compared. A store
//! that returns something without checking is not a content store, it is a
//! guess about what was there.
//!
//! # What changes with the production CAS
//!
//! The M9 CAS was correct in its central guarantee but not operable as the
//! basis of a product that receives client bytes:
//!
//! - **It wrote the temporary file with a name per digest.** Two producers that
//!   upload the same content at the same time wrote to the **same**
//!   temporary file, and the rename of one could publish the bytes
//!   of the other. Now each write in progress has its **own** staging
//!   file, and the commit is the only thing that publishes.
//! - **It buffered the whole content.** `put(&[u8])` already received the
//!   content in memory. Now there is a write session that accepts
//!   parts: process memory does not grow with the size of the artifact.
//! - **It did not validate what it published.** The commit checks the algorithm,
//!   length and digest against what the client declares, and if it does not
//!   match, the staging is removed and **no visible reference
//!   remains**.
//! - **It did not distinguish failures.** A disk error and a content that is not
//!   there both came out as `NotFound`. Now each failure has its error:
//!   what is not there, what is broken and what could not be read.
//! - **It did not know how to clean itself.** Writes left half done when
//!   a process crashes stay on disk forever. Now there is staging with
//!   expiry and an operation that cleans it.
//!
//! And what does **not** change is the guarantee: the same content is not stored
//! twice, and what comes out by the digest is what went in.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use hodei_evidence::{ContentDigest, DigestAlgorithm};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::reclaim::{
    BlobReclaim, ConditionalBlob, ConditionalOutcome, Reclaimed, StoredBlob, VersionMarker,
};

/// The directory, inside the store root, where writes in progress
/// live.
const STAGING_DIR: &str = "staging";

/// The directory, inside the store root, where the sidecar objects of
/// the store live (HSP-417): the small authenticated evidence that
/// accompanies the content. It is NOT part of the blob space -- the
/// census scans the two-character shards, never this directory --, so a
/// sidecar is never listed, never reclaimed as a blob, and never
/// collides with a digest-named object.
const SIDECAR_DIR: &str = "manifests";

/// Why the content store could not do what it was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobError {
    /// The content is not there.
    NotFound,
    /// The content read does not match its digest.
    Corrupted {
        /// The digest that was requested.
        expected: ContentDigest,
        /// The digest of what was read.
        found: ContentDigest,
    },
    /// The content does not have the length that was expected.
    LengthMismatch {
        /// The length that was expected.
        expected: u64,
        /// The length the content has.
        found: u64,
    },
    /// The content is not the one that was declared.
    DigestMismatch {
        /// The digest that was declared.
        expected: ContentDigest,
        /// The digest the content has.
        found: ContentDigest,
    },
    /// The digest algorithm is not computed by this store.
    UnsupportedAlgorithm(String),
    /// The write session no longer accepts more operations.
    SessionClosed,
    /// The store is not available.
    Unavailable(String),
}

impl std::fmt::Display for BlobError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(formatter, "the content is not there"),
            Self::Corrupted { expected, found } => write!(
                formatter,
                "the content does not match its digest: {expected} was asked and {found} is there"
            ),
            Self::LengthMismatch { expected, found } => write!(
                formatter,
                "the content is {found} bytes long and {expected} were expected"
            ),
            Self::DigestMismatch { expected, found } => write!(
                formatter,
                "the content does not match what was declared: {expected} was declared and {found} is there"
            ),
            Self::UnsupportedAlgorithm(algorithm) => write!(
                formatter,
                "the store cannot compute digests with {algorithm}"
            ),
            Self::SessionClosed => {
                write!(formatter, "the write session is closed")
            }
            Self::Unavailable(reason) => {
                write!(formatter, "the store is not available: {reason}")
            }
        }
    }
}

/// How a read behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadPolicy {
    /// The digest is recomputed and compared with the requested one.
    ///
    /// It is the default policy, and the only one that can be used for
    /// client content: what comes out has to be what went in.
    Verify,
    /// It is read without recomputing, for already verified content.
    ///
    /// It saves the recomputation, and checks **nothing**: using it on
    /// unverified content is returning a guess.
    Trust,
}

/// The interval of a content a read session serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadRange {
    /// Where the interval starts, in bytes from the origin of the content.
    pub offset: u64,
    /// How many bytes the interval holds.
    pub length: u64,
}

/// What a native read session is asked for (HSP-401).
///
/// Opening a session fixes three facts at once: the object (by digest),
/// the interval to serve, and the length the caller expects the content
/// to have. The verdict on every claim comes **before the first byte**:
/// a session that lies is never opened, and once it is opened it serves
/// exactly what it declared or fails closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReadRequest {
    /// The interval to serve; `None` serves the whole content.
    pub range: Option<ReadRange>,
    /// The total length the caller expects the content to have. A
    /// disagreement with the source fails closed with `LengthMismatch`
    /// at open, before any byte is emitted.
    pub expected_length: Option<u64>,
}

impl ReadRequest {
    /// The request for the interval `[offset, offset + length)`.
    pub fn the_range(offset: u64, length: u64) -> Self {
        Self {
            range: Some(ReadRange { offset, length }),
            expected_length: None,
        }
    }
}

/// The facts fixed when a read session was opened.
///
/// Whoever holds the session holds the object: these are the only facts
/// the session serves, and they were settled once, at open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadSessionInfo {
    /// The digest asked for: the only content this session serves.
    pub digest: ContentDigest,
    /// The total length of the content, as the source declared it at open.
    pub total_length: u64,
    /// Where this session starts, in bytes from the origin of the content.
    pub offset: u64,
    /// How many bytes this session emits in total, interval included.
    pub length: u64,
}

/// How many bytes one `next_chunk` of a read session carries at most.
///
/// The bound is the session's memory budget per ask: a reader that wants
/// less takes less, and a reader that asks in a loop never holds more
/// than one chunk at a time. The object store is exempt: its chunks are
/// the transport's own buffers, which are bounded by the SDK's body.
pub const READ_CHUNK_BYTES: usize = 64 * 1024;

/// The largest chunk a strict reader accepts at receipt, whatever the
/// transport's own contract is.
///
/// [`READ_CHUNK_BYTES`] is the contract of a read session that keeps
/// it, but the transports that cannot keep it -- an object store's body
/// is the transport's own buffer -- hand over chunks of their own
/// size. This is the bound above which a source breaks the contract in
/// a way that threatens the reader's memory: the chunk is refused **at
/// receipt**, before the reader copies it into a buffer or hands it to
/// the disk, because a reader that copies first has already paid for
/// the memory.
pub const READ_CHUNK_CEILING_BYTES: usize = 8 * 1024 * 1024;

/// The observed origin of a native read, never inferred from configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadOrigin {
    /// A verified local hot-cache entry supplied the session.
    HotCache,
    /// This cache layer fetched from its underlying source.
    Underlying,
    /// A multi-session read observed both sources.
    Mixed,
    /// The implementation does not expose the origin.
    Unknown,
}

/// Accumulates the observed origins of a read comprising multiple sessions.
#[derive(Debug, Clone, Default)]
pub struct ReadOriginTracker(std::sync::Arc<std::sync::atomic::AtomicU8>);

impl ReadOriginTracker {
    /// Adds one session's origin. Unknown remains unknown even alongside known origins.
    pub fn observe(&self, origin: ReadOrigin) {
        let bits = match origin {
            ReadOrigin::HotCache => 1,
            ReadOrigin::Underlying => 2,
            ReadOrigin::Mixed => 3,
            ReadOrigin::Unknown => 4,
        };
        self.0.fetch_or(bits, Ordering::Relaxed);
    }

    /// Returns mixed only if both known origins were observed and none was unknown.
    pub fn origin(&self) -> ReadOrigin {
        match self.0.load(Ordering::Relaxed) {
            1 => ReadOrigin::HotCache,
            2 => ReadOrigin::Underlying,
            3 => ReadOrigin::Mixed,
            _ => ReadOrigin::Unknown,
        }
    }
}

/// A native read in progress (HSP-401).
///
/// The session is the reading counterpart of [`BlobWriteSession`]: it is
/// opened once, it is bound to **one** object of **one** source, and it
/// serves bytes in parts, so that process memory does not grow with the
/// size of the artifact.
///
/// What the session promises, and what it does not:
///
/// - It does **not** promise the SHA-256 of what it serves: it is an
///   internal transport, and it verifies lengths and ranges, not
///   digests. The reader that needs the cryptographic verdict computes
///   the digest itself, or asks the store for a verifying read
///   (`get`), which stays as it is.
/// - It serves exactly [`ReadSessionInfo::length`] bytes, starting at
///   [`ReadSessionInfo::offset`], and then it is exhausted. A source
///   that runs out early is a length lie: `LengthMismatch`, and the
///   session closes.
/// - `next_chunk` answers `Ok(None)` when the interval is exhausted,
///   and keeps answering `None`; after [`BlobReadSession::close`] it
///   answers `SessionClosed`. Any error also closes the session: the
///   next ask says `SessionClosed`, never a half state.
#[async_trait::async_trait]
pub trait BlobReadSession: Send {
    /// The facts fixed at open: the object, its total length, the
    /// interval served.
    fn the_info(&self) -> &ReadSessionInfo;

    /// The observed source, or unknown when the adapter cannot say.
    fn read_origin(&self) -> ReadOrigin {
        ReadOrigin::Unknown
    }

    /// Reports that bytes this session served failed authentication at
    /// the layer above: a complete block did not check against its
    /// sealed evidence.
    ///
    /// The verifying layer calls this BEFORE [`Self::close`] and keeps
    /// the session pinned until then: the report invalidates the
    /// served copy for FUTURE reads; it never switches the source of
    /// the read in progress, and the rejected block is never handed
    /// out. The default is a plain transport's answer: it owns no
    /// copy, so it has nothing to invalidate. A session that serves a
    /// copy owned by a cache overrides this to evict that copy.
    /// Reporting is idempotent and is not an error: `close` keeps its
    /// own verdict.
    fn report_corruption(&mut self) {}

    /// The next part of the interval, or `None` when it is exhausted.
    async fn next_chunk(&mut self) -> Result<Option<Bytes>, BlobError>;

    /// How many bytes this session has emitted so far.
    fn bytes_read(&self) -> u64;

    /// Closes the session: the source is released and no more bytes are
    /// served. Closing twice is not an error.
    async fn close(&mut self) -> Result<(), BlobError>;
}

/// What a commit expects to find.
///
/// A commit does not publish "what has come in": it publishes **exactly** what
/// the client declares. If anything does not match, nothing is published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitExpectation {
    /// The digest of the expected content.
    pub digest: ContentDigest,
    /// The length of the expected content, in bytes.
    pub length: u64,
}

impl CommitExpectation {
    /// The expectation for content already held in memory.
    pub fn of(bytes: &[u8]) -> Self {
        Self {
            digest: ContentDigest::of_bytes(bytes),
            length: bytes.len() as u64,
        }
    }
}

/// A write in progress.
///
/// The bytes come in parts and the commit publishes the whole content or
/// publishes nothing: a half-written blob **never** remains.
#[async_trait::async_trait]
pub trait BlobWriteSession: Send {
    /// Adds a part to the content in progress.
    async fn append(&mut self, chunk: &[u8]) -> Result<(), BlobError>;

    /// Publishes the content if and only if it is exactly the expected one.
    ///
    /// If the algorithm, length or digest do not match, the staging
    /// is removed and the error says so: no visible reference remains.
    async fn commit(&mut self, expectation: CommitExpectation) -> Result<ContentDigest, BlobError>;

    /// Discards the content in progress.
    async fn abort(&mut self) -> Result<(), BlobError>;

    /// How many bytes have been written.
    fn bytes_written(&self) -> u64;

    /// The digest of what has been written.
    ///
    /// It is computed as the parts pass through, and it is the same digest that the
    /// commit is going to check: whoever consults it does not recompute it
    /// on their own, because two computations of the same content are two
    /// opportunities to disagree.
    fn the_digest(&self) -> ContentDigest;

    /// Where it is being written, if the store has that notion.
    ///
    /// It serves to check that two writes in progress do **not** share a
    /// file: it is what guarantees that two producers of the same
    /// content do not step on each other.
    fn the_staging_path(&self) -> Option<&Path>;

    /// The **persistable** identifier of this staging.
    ///
    /// A durable session registry keeps this handle and, when
    /// reopening the session in another process, hands it back to
    /// [`BlobStore::resume`] so that the store recovers the exact
    /// write: the file path in the file store, the `key`/`upload_id`
    /// pair of the multipart in the object store. `None` says
    /// that this store cannot reopen a write: its sessions
    /// die with the process, as always.
    ///
    /// Since HSP-412 a session's staging can be LAZY -- the object
    /// store's upload materializes when the first part flies --, so
    /// `None` here can also mean "nothing durable exists yet", which is
    /// not the same as "cannot reopen". A registry that needs durability
    /// asks [`BlobWriteSession::the_durable_handle`], which materializes
    /// what the handle will name.
    fn the_staging_handle(&self) -> Option<String> {
        None
    }

    /// The handle the journal persists, materializing first what is
    /// still lazy (HSP-412).
    ///
    /// The default maps [`BlobWriteSession::the_staging_handle`]: for a
    /// session whose staging already exists (the file store's file, the
    /// parts that already flew), asking is enough. A store whose upload
    /// materializes on demand overrides this: the journal's handle must
    /// name a REAL upload -- another replica resumes by it --, so the
    /// store creates it here, exactly once, when the session becomes the
    /// authority's. `None` says nothing durable exists and none could be
    /// made: the session stays local.
    async fn the_durable_handle(&mut self) -> Option<String> {
        self.the_staging_handle().map(|handle| handle.to_owned())
    }

    /// Whether the session digest covers **all** the bytes of the staging.
    ///
    /// A session reopened cold may not have the hasher of the
    /// content that is already in the store --this is the case of the resumed
    /// multipart, whose already uploaded parts do not pass through here again--.
    /// Whoever closes must not compare a partial digest against what was
    /// declared: the store checks the whole content on publishing,
    /// which is the usual promise --nothing that does not add up is published--.
    fn the_digest_covers_all(&self) -> bool {
        true
    }

    /// Marks the write as **durable**: its staging survives the
    /// Drop of the handle.
    ///
    /// A registry with a journal can be left without a local handle (cache
    /// evicted, replica changed) without that meaning that nobody
    /// abandoned the upload: what decides the fate of the staging is the
    /// journal --commit, explicit abort or sweep--, not the last Drop.
    fn mark_durable(&mut self) {}

    /// Releases the local handle **without deleting** the durable staging.
    ///
    /// It is the hand that changes replica: the registry leaves the store
    /// closed --and its advisory lock free for another replica to
    /// claim-- after each request, when nothing remains below
    /// the offset that the authority declared
    /// ([`BlobWriteSession::flush_durable`]). A handle released here is not
    /// an abandonment: the authority remains open and the resume picks up
    /// the write by its handle.
    fn detach(&mut self) -> Result<(), BlobError> {
        // By default there is no durable staging to release: closing is
        // closing, and the store's Drop does its usual cleanup.
        Ok(())
    }

    /// The bytes that are **already in** the store, not in the buffer of the
    /// handle.
    ///
    /// In a multipart, an uploaded part is durable and what remains in the
    /// buffer is not: if the process dies, the journal's authority can only
    /// declare what the store has. The registry uses this to
    /// know whether it **can release** the handle without losing bytes: only when
    /// what is durable reaches what was written. A journal advances up to here, never
    /// beyond.
    fn the_durable_offset(&self) -> u64 {
        self.bytes_written()
    }

    /// Leaves in the store what is already durable and returns that offset: what
    /// survives the death of this process.
    ///
    /// The journal can only advance up to here. In the file store
    /// it is the synced file --everything written--. In the
    /// multipart it is the parts **confirmed** by the server, with those
    /// in flight already collected: what remains in the buffer did not
    /// leave the process, and the client resends it against the `Range` that
    /// the authority declares.
    async fn flush_durable(&mut self) -> Result<u64, BlobError> {
        Ok(self.bytes_written())
    }
}

/// The write route's hasher ledger (HSP-414 AC4): how many SHA-256
/// instances the process **started** to settle content identity on a
/// store's streaming write route -- the session's own hasher at
/// `begin`/`begin_declared`/`resume`, and the staged verifications a
/// cold publication runs. One ordinary upload worth exactly ONE start
/// (HSP-414 AC1): the session's hasher is the single owner of the
/// identity digest. Deliberate `Sha256::new()` sites count; a
/// `finalize` over a clone of an existing hasher is a snapshot, not a
/// new computation, and does not count. `put` and the read routes are
/// other routes and keep their own accounts.
#[derive(Debug, Default)]
pub struct WriteHashLedger {
    started: std::sync::atomic::AtomicU64,
}

impl WriteHashLedger {
    /// One hasher more was started on the write route.
    pub fn one_more_hasher(&self) {
        self.started
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// The hashers started so far.
    pub fn the_started(&self) -> u64 {
        self.started.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// The content store.
#[async_trait::async_trait]
pub trait BlobStore: Send + Sync {
    /// Stores the content and returns its digest.
    ///
    /// Storing the same content twice is not an error nor does it store it twice:
    /// the digest is the identity, and what has that digest is already
    /// there.
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError>;

    /// Reads the content of a digest.
    ///
    /// What is returned has **the requested digest**, and the store
    /// checks it before returning it.
    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError>;

    /// Whether the content is there.
    ///
    /// This says whether the content **is there**, not whether it is **intact**: integrity
    /// is checked with `verify` or with a verifying read. A store
    /// that uses this to assert that its bytes are those its digest says
    /// is lying.
    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError>;

    /// Opens a streaming write session.
    ///
    /// The session is the way to upload content that does not fit in memory:
    /// the bytes come in in parts and the commit publishes the whole.
    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError>;

    /// Opens a streaming write session for content whose digest is
    /// already known (HSP-412).
    ///
    /// The declared digest is the write strategy's strongest
    /// precondition: the CAS key is known BEFORE any byte moves, and a
    /// store that can prove the whole chain -- the expected digest up
    /// front, the complete-hash proof at the commit, and a final
    /// write whose condition the backend really honors -- may open its
    /// upload directly on that key and publish with ONE conditioned
    /// final write. What cannot be proven is never guessed: the default
    /// opens the ordinary session, whose publication keeps its staging,
    /// and the commit validates the declared digest exactly as always.
    /// The digest travels as an expectation only; nothing is published
    /// because it was declared -- the commit's proof rules.
    async fn begin_declared(
        &self,
        _expected: &ContentDigest,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.begin().await
    }

    /// Reopens a write in progress by the handle left by
    /// [`BlobWriteSession::the_staging_handle`].
    ///
    /// It is the path of a **durable** session registry: a session
    /// opened on one replica is resumed on another without losing the bytes
    /// that are already in the store. The handle is opaque to the
    /// caller --a path of the store's own, a
    /// `key`/`upload_id` pair-- and the `written` offset is what the journal
    /// declared: the store accepts it as truth **only if what is
    /// in the staging matches it**; if not, the resume fails and the
    /// registry aborts the session, never resuming it over doubtful
    /// bytes.
    ///
    /// The default says that this store does not reopen: a session of its own
    /// dies with the process.
    async fn resume(
        &self,
        _handle: &str,
        _written: u64,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        Err(BlobError::Unavailable(
            "this store cannot reopen an in-progress write".to_owned(),
        ))
    }

    /// Reads the content applying an explicit policy.
    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError>;

    /// The length of the content, without reading it.
    async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError>;

    /// How long ago the content was last written or reused, from metadata only
    /// (HSP-326).
    ///
    /// `Ok(None)` means the store keeps no such date: it is "unknown", never
    /// "old". It reads nothing of the content and writes nothing.
    async fn age(&self, digest: &ContentDigest) -> Result<Option<Duration>, BlobError> {
        let _ = digest;
        Ok(None)
    }

    /// Reads a **range** of the content.
    ///
    /// The range starts at `offset` and has `length` bytes. It is the way
    /// to serve a part of a content without fetching the whole content:
    /// an HTTP `Range` cannot ask for one byte and force the store
    /// to read it all.
    ///
    /// If the content does not cover the range, the error is
    /// `LengthMismatch`: the store does not return a short range as if
    /// it were the requested one, because a client that asks for 100 bytes and receives 40
    /// cannot know that 60 are missing.
    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BlobError>;

    /// Opens a **native read session** over a content (HSP-401).
    ///
    /// It is the reading counterpart of `begin`: the session fixes the
    /// object, the interval and the expected length once, at open, and
    /// then serves bytes in parts through a [`BlobReadSession`]. The
    /// bytes do not pass through the process whole: the file store reads
    /// its descriptor incrementally, the object store consumes the
    /// transport's own stream of one continuous GET (a Range GET for an
    /// interval).
    ///
    /// The verdicts, all closed and named, all **before the first byte**:
    ///
    /// - the content is not there: `NotFound`;
    /// - the interval does not exist (offset past the end, or a range
    ///   that goes past it): `LengthMismatch`, the same verdict
    ///   `read_range` gives;
    /// - the source disagrees with `expected_length`:
    ///   `LengthMismatch` saying what was expected and what is there;
    /// - the source breaks or serves a different length than it
    ///   declared: `Unavailable` or `LengthMismatch` from the session,
    ///   which closes itself.
    ///
    /// The session does **not** promise the SHA-256 of what it serves:
    /// it is a transport. The reader that needs the cryptographic verdict
    /// computes it itself over the bytes as they pass -- which is what
    /// keeps the verification bounded -- or asks the store for its own
    /// verdict with `verify`, which is the store's answer and carries no
    /// promise about the bytes it consumes.
    ///
    /// The default says this store does not open sessions, and it says
    /// so by its name: a store that cannot stream fails closed when
    /// asked, it does not fall back to reading the whole content into
    /// memory behind the caller's back.
    async fn open_read(
        &self,
        digest: &ContentDigest,
        _request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        let _ = digest;
        Err(BlobError::Unavailable(
            "this store does not open native read sessions".to_owned(),
        ))
    }

    /// Checks that the content is still the one its digest says.
    ///
    /// If the content is not there, the error is `NotFound`; if it is there but does not
    /// correspond to its digest, the error is `Corrupted`. They are distinct
    /// failures and are not confused.
    ///
    /// This is the verdict of THE STORE, and the store answers it in its own
    /// way: the verdict says whether the content is sound, and it promises
    /// NOTHING about the bytes it consumes to reach it. A store may well
    /// read the whole object to compute the digest, and no ceiling over
    /// those bytes is declared here.
    ///
    /// So a caller that needs a bounded verification -- one that stops
    /// reading when the content grows past a declared ceiling, and never
    /// collects the object in the process -- does not use this: it opens a
    /// read session and hashes the bytes as they pass. The two are not
    /// interchangeable, and this one is never the answer to "how many bytes
    /// may a verification read?".
    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError>;

    /// Whether this store hands out native read sessions.
    ///
    /// It is the declaration that decides where the fallback of a
    /// maintenance open belongs. A store that declares its sessions and
    /// fails an open anyway is having a transient break, and a transient
    /// break never degrades a bounded transfer into a whole-object read;
    /// only a store that declares NO sessions may be answered by its own
    /// verified read. The declaration travels with the capability, not
    /// with the error: a caller never has to guess from the text of an
    /// error whether the store streams.
    fn opens_read_sessions(&self) -> bool {
        false
    }

    /// The store's own strict verification, when it has one.
    ///
    /// A store that can prove its content in ONE pass -- and fall back
    /// to another source when the first does not prove itself -- needs
    /// to stage the content before it serves it, and the reader that
    /// asks for it must not stage it again: two copies of the same
    /// content and two reservations of the same bytes are what this
    /// seam avoids.
    ///
    /// `None` says the store has no such seam: the reader verifies it
    /// the ordinary way, and the store is opened as a plain session.
    fn the_verified_source(&self) -> Option<&dyn crate::verified_read::VerifiedContentSource> {
        None
    }

    /// Opens a pinned range for an authenticated manifest reader, if supported.
    ///
    /// Unlike `open_read`, this capability need not prove the whole digest:
    /// the caller MUST authenticate the manifest and verify every complete
    /// block before emitting bytes. The session fixes one candidate at open;
    /// failures after open are explicit, never a switch to another candidate.
    /// Implementations read only the requested range, without a whole-object
    /// proof or spool. Decorators must preserve this capability and the
    /// strict verified-source capability, including reservation ownership.
    /// `None` retains the ordinary per-block session route.
    async fn open_manifest_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Option<Box<dyn BlobReadSession>>, BlobError> {
        let _ = (digest, request);
        Ok(None)
    }

    /// The byte-reclaim view, if the store has it.
    ///
    /// A store that cannot list or delete with a barrier cannot be
    /// collected: the collector refuses instead of guessing.
    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        None
    }

    /// The conditional-delete view, if the store has it (HSP-192,
    /// AC2).
    ///
    /// A store without a safe conditional capability can still be
    /// collected in legacy mode; what it cannot do is take part in a
    /// coordinated pass over the original key without versioned
    /// quarantine. The collector asks this, not a configuration
    /// flag.
    fn conditional(&self) -> Option<&dyn crate::reclaim::ConditionalBlob> {
        None
    }

    /// The write route's hasher ledger, when the store keeps one
    /// (HSP-414 AC4). `None` says the store does not count: no witness,
    /// no claim.
    fn the_write_hash_ledger(&self) -> Option<&WriteHashLedger> {
        None
    }

    /// Keeps a **sidecar** object of the store's own namespace (HSP-417).
    ///
    /// A sidecar is small authenticated evidence that accompanies the
    /// content -- the per-fragment integrity manifest -- under a name the
    /// store's convention derives. It is NOT a blob: the census does not
    /// list it, the digest does not deduplicate it, and it dies with its
    /// content on the collector's path.
    ///
    /// The default says this store keeps no sidecar: writing one is an
    /// explicit refusal, never a silent guess. A store that cannot keep
    /// the evidence simply does not have it, and its reads take the
    /// conservative route.
    async fn put_sidecar(&self, name: &str, bytes: &[u8]) -> Result<(), BlobError> {
        let _ = (name, bytes);
        Err(BlobError::Unavailable(
            "this store does not keep sidecar objects".to_owned(),
        ))
    }

    /// The sidecar of a name, if the store keeps one.
    ///
    /// `Ok(None)` says there is no evidence for that name: the reads take
    /// the conservative route, never a guess. The default answers `None`
    /// because a store that cannot keep sidecars cannot have them either.
    async fn get_sidecar(&self, name: &str) -> Result<Option<Vec<u8>>, BlobError> {
        let _ = name;
        Ok(None)
    }

    /// The sidecar of a name, read under a bound.
    ///
    /// The evidence is small by definition, and the bound is checked
    /// BEFORE the bytes are collected wherever the store can: a sidecar
    /// past `max_bytes` is not evidence -- it is refused with
    /// [`BlobError::LengthMismatch`] naming the bound and the size, and
    /// the reads take the conservative route, never an unbounded
    /// collection.
    ///
    /// The default cannot bound the transport, so it applies the bound
    /// right after the store's own read: stores that can look at the
    /// size first -- a file's metadata, an object's head -- override
    /// this and refuse before one byte moves.
    async fn get_sidecar_bounded(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, BlobError> {
        match self.get_sidecar(name).await? {
            Some(bytes) if bytes.len() > max_bytes => Err(BlobError::LengthMismatch {
                expected: max_bytes as u64,
                found: bytes.len() as u64,
            }),
            answer => Ok(answer),
        }
    }

    /// Removes the sidecar of a name, on the lifecycle's path.
    ///
    /// Removing what is not there is not an error. The default does
    /// nothing: a store that keeps no sidecars has nothing to remove.
    async fn remove_sidecar(&self, name: &str) -> Result<(), BlobError> {
        let _ = name;
        Ok(())
    }
}

/// The content store in a directory.
///
/// The blob lives at `<directory>/<ab>/<cd>/<digest>`: the first two
/// characters spread the files across directories, which is what makes
/// a directory with a million blobs not a problem for the file
/// system.
///
/// And the writes in progress live apart, in
/// `<directory>/staging/<id>.part`, with a name **of its own** for each
/// write: two producers of the same content never share a file.
pub struct FileBlobStore {
    root: PathBuf,
    /// The barrier between publishing a blob and collecting it.
    ///
    /// The commits that publish or reuse a blob, and the collector's
    /// delete, go through here: neither sees the other's work half done.
    gate: Arc<tokio::sync::Mutex<()>>,
    /// The write route's hasher ledger (HSP-414 AC4), shared with every
    /// session the store opens.
    hash_ledger: Arc<WriteHashLedger>,
}

impl FileBlobStore {
    /// The store over a directory.
    ///
    /// The directory is created if it is not there.
    pub fn new(root: impl AsRef<Path>) -> Result<Self, BlobError> {
        let root = root.as_ref().to_path_buf();
        std::fs::create_dir_all(&root)
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        Ok(Self {
            root,
            gate: Arc::new(tokio::sync::Mutex::new(())),
            hash_ledger: Arc::new(WriteHashLedger::default()),
        })
    }

    /// Where a blob lives.
    pub fn the_path_of(&self, digest: &ContentDigest) -> PathBuf {
        blob_path(&self.root, digest)
    }

    /// The directory where the writes in progress live.
    pub fn the_staging_dir(&self) -> PathBuf {
        self.root.join(STAGING_DIR)
    }

    /// The directory where the sidecar objects live (HSP-417).
    pub fn the_sidecar_dir(&self) -> PathBuf {
        self.root.join(SIDECAR_DIR)
    }

    /// Where a sidecar of a name lives, within the store root.
    ///
    /// The name is validated: a sidecar is written under the store root
    /// and never outside it.
    fn the_sidecar_path(&self, name: &str) -> Result<PathBuf, BlobError> {
        if !is_a_sidecar_name(name) {
            return Err(BlobError::Unavailable(format!(
                "the sidecar name is not of this store: {name:?}"
            )));
        }
        Ok(self.root.join(name))
    }

    /// Removes every manifest sidecar of a digest (HSP-510): the
    /// legacy slot and all its hash-named tables -- standing,
    /// superseded and never-anchored alike. This is the collector's
    /// sweep, called only when the content itself is being reclaimed
    /// (or is already gone), under the gate the reclaim already
    /// holds: versions are kept while their blob lives, and die with
    /// it -- there is no separate sweeper of live versions.
    ///
    /// Best effort, like the legacy removal it replaces: an isolated
    /// failure is not a failure of the reclaim (the blob is gone, the
    /// verdict stands; an orphan sidecar is fail-closed) and the
    /// next pass -- the `Gone` route sweeps again -- retries.
    /// A staging temp of an in-progress sidecar write is not a
    /// manifest sidecar of the digest ([`is_a_manifest_sidecar_of`])
    /// and is never touched here.
    async fn remove_the_sidecars_of(&self, digest: &ContentDigest) {
        let Ok(mut entries) = tokio::fs::read_dir(self.the_sidecar_dir()).await else {
            return;
        };
        // The listing brings bare file names: collect them first,
        // then rebuild the full sidecar name (`manifests/<name>`) --
        // the predicate judges the full name, and `the_sidecar_path`
        // validates it before any path is built from it.
        let mut names = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        for name in names {
            let full = format!("{SIDECAR_DIR}/{name}");
            if !is_a_manifest_sidecar_of(&full, digest) {
                continue;
            }
            if let Ok(path) = self.the_sidecar_path(&full) {
                let _ = tokio::fs::remove_file(path).await;
            }
        }
    }

    /// The writes in progress that exist right now.
    ///
    /// Only those that are **of this store**: staging is a convention
    /// of the directory, and a file with another name there is not a
    /// write in progress of ours. They are listed with the age they have, and a
    /// file whose date cannot be read is **not** listed: without a date there is no
    /// age, and what is not known is not touched.
    pub fn staging_entries(&self) -> Result<Vec<StagingEntry>, BlobError> {
        let mut entries = Vec::new();
        let read = match std::fs::read_dir(self.the_staging_dir()) {
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(entries),
            Err(error) => return Err(BlobError::Unavailable(error.to_string())),
        };
        for entry in read {
            let entry = entry.map_err(|error| BlobError::Unavailable(error.to_string()))?;
            let name = entry.file_name();
            if !is_a_staging_file(&name.to_string_lossy()) {
                continue;
            }
            let metadata = entry
                .metadata()
                .map_err(|error| BlobError::Unavailable(error.to_string()))?;
            let Some(modified) = metadata.modified().ok() else {
                // Without a date nothing can be decided: the file stays.
                continue;
            };
            let age = SystemTime::now()
                .duration_since(modified)
                .unwrap_or(Duration::ZERO);
            entries.push(StagingEntry {
                path: entry.path(),
                length: metadata.len(),
                age,
            });
        }
        Ok(entries)
    }

    /// Removes the writes in progress older than `max_age`.
    ///
    /// It is the recovery operation: a process that crashes halfway through
    /// an upload leaves its staging on disk, and that staging is never
    /// published. With expiry, it cleans itself up.
    ///
    /// What decides is not the age, but the **lock**: while a
    /// write lives, its file is locked by the process that
    /// writes, and a locked file is not deleted. That is why age is the
    /// margin of prudence and not the criterion: an old file from an
    /// upload that has gone hours without writing is still from a live
    /// upload, and pulling it out from under it breaks the upload.
    ///
    /// A file that could not be deleted is **not** a reason for the
    /// store not to serve: a warning is given and it carries on. What it cannot delete is a
    /// disk problem, not a reason not to start.
    pub fn clean_expired_staging(&self, max_age: Duration) -> Result<StagingCleanup, BlobError> {
        let mut cleanup = StagingCleanup::default();
        for entry in self.staging_entries()? {
            if entry.age < max_age {
                continue;
            }
            // The lock says whether someone is writing this file:
            // if so, it belongs to a live upload and is not touched.
            let file = match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&entry.path)
            {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => match std::fs::OpenOptions::new().read(true).open(&entry.path) {
                    Ok(file) => file,
                    Err(error) => {
                        cleanup
                            .failed
                            .push((entry.path.display().to_string(), error.to_string()));
                        continue;
                    }
                },
            };
            match file.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => {
                    cleanup.alive += 1;
                    continue;
                }
                Err(std::fs::TryLockError::Error(error)) => {
                    cleanup
                        .failed
                        .push((entry.path.display().to_string(), error.to_string()));
                    continue;
                }
            }
            match std::fs::remove_file(&entry.path) {
                Ok(()) => cleanup.removed += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    cleanup
                        .failed
                        .push((entry.path.display().to_string(), error.to_string()));
                }
            }
        }
        Ok(cleanup)
    }
}

/// The sidecar name of the integrity manifest of a digest (HSP-417):
/// the store's convention for the evidence that accompanies the content.
/// The manifest module seals and reads under this name; the collector's
/// path removes it with the blob.
pub fn the_manifest_sidecar_name(digest: &ContentDigest) -> String {
    format!("{SIDECAR_DIR}/{}", digest.value)
}

/// Whether a sidecar name is a manifest sidecar OF a digest (HSP-510):
/// the legacy single-slot name ([`the_manifest_sidecar_name`]) or one
/// immutable hash-named table of that content,
/// `manifests/<digest>-<64 hex>` -- the manifest digest the name
/// carries. One shared predicate for both collectors (file here, S3 in
/// its lifecycle): exact names only, so a staging temp of the file
/// store's atomic sidecar write (`<name>.<session>-tmp`), a longer
/// look-alike, or another content's table is never swept as this
/// digest's evidence.
pub fn is_a_manifest_sidecar_of(name: &str, digest: &ContentDigest) -> bool {
    if name == the_manifest_sidecar_name(digest) {
        return true;
    }
    let Some(suffix) = name
        .strip_prefix(SIDECAR_DIR)
        .and_then(|rest| rest.strip_prefix('/'))
        .and_then(|rest| rest.strip_prefix(&digest.value))
        .and_then(|rest| rest.strip_prefix('-'))
    else {
        return false;
    };
    suffix.len() == 64 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Whether the name is a sidecar of this store (HSP-417).
///
/// A sidecar name is a single safe component under the evidence's OWN
/// namespace -- the convention of the manifest module is
/// `manifests/<64 hex>` -- and never anything else: no leading slash, no
/// `..` component, no control character, and ALWAYS under `manifests/`,
/// so a sidecar write can never reach a blob of this store
/// (`blobs/ab/cd/<hex>` on the object store, `ab/cd/<hex>` on the file
/// store) even if a future caller passes a wrong name. Anything else is
/// refused, not written.
///
/// Public because the convention is shared: the object stores apply the
/// same rule to the same names (HSP-417).
pub fn is_a_sidecar_name(name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix(SIDECAR_DIR)
        .and_then(|rest| rest.strip_prefix('/'))
    else {
        return false;
    };
    !rest.is_empty()
        && !rest.contains('/')
        && rest != ".."
        && rest
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// Whether the name is that of a write in progress of this store.
///
/// The pattern is set by `new_session_id`: `<pid>-<nanos:x>-<counter:x>.part`.
/// A file with another name in the staging directory is not of this
/// store: it is not listed, not deleted and not counted.
fn is_a_staging_file(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".part") else {
        return false;
    };
    let mut parts = stem.split('-');
    let (Some(pid), Some(nanos), Some(counter), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    !pid.is_empty()
        && pid.bytes().all(|byte| byte.is_ascii_digit())
        && !nanos.is_empty()
        && nanos.bytes().all(|byte| byte.is_ascii_hexdigit())
        && !counter.is_empty()
        && counter.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// What happened when cleaning the staging.
///
/// The cleanup does **not** fail: a file that could not be deleted is counted and
/// a warning is given, and the store keeps serving. What is needed to
/// count it is this.
///
/// Shared by both backends: for the file one the identifier
/// is the path; for the object one, the key. Both are displayed the same.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StagingCleanup {
    /// How many leftovers were removed.
    pub removed: usize,
    /// How many leftovers there were that are being written right now.
    ///
    /// They are from live uploads: they are not touched.
    pub alive: usize,
    /// The leftovers that could not be deleted, with their reason.
    pub failed: Vec<(String, String)>,
}

/// A write in progress in the file store.
///
/// The staging is deleted only if the session is abandoned without committing: the
/// `Drop` cleans it up, so that an error, a `?` or a panic leave no
/// garbage on disk.
pub struct FileBlobWriteSession {
    root: PathBuf,
    gate: Arc<tokio::sync::Mutex<()>>,
    staging_path: PathBuf,
    file: Option<tokio::fs::File>,
    hasher: Sha256,
    written: u64,
    open: bool,
    /// The registry journal declared the session durable: the handle's Drop
    /// does **not** touch the staging. Its fate is decided by the journal.
    durable: bool,
    /// Whether the local hasher covers the whole staging. A handle reopened
    /// cold has not seen again the bytes that were already in the file: its
    /// local digest is partial, and the commit checks the complete
    /// content before publishing.
    covers_all: bool,
    /// The write route's hasher ledger (HSP-414 AC4) this session reports
    /// its deliberate hasher starts to.
    hash_ledger: Arc<WriteHashLedger>,
}

impl FileBlobWriteSession {
    /// The staging file of this write.
    pub fn the_staging_path(&self) -> &Path {
        &self.staging_path
    }

    /// The handle over an already existing staging file, in append mode.
    ///
    /// The resume of a journal goes through here: the file lock
    /// --the `try_lock` of `begin`-- is claimed and the file is trimmed to the offset that the
    /// authority declared. Without the lock, the upload is still writing on
    /// another replica and this resume fails: there are not two writers of the same
    /// staging.
    ///
    /// A file **longer** than declared is not an error: these are the
    /// bytes that a writer wrote and did not manage to record before
    /// dying. They are trimmed --never published ahead of the
    /// authority--, and the upload continues from the declared offset. A
    /// shorter one would be: the authority cannot owe bytes to the disk.
    ///
    /// The hasher is NOT walked here: a resume can happen on every
    /// request and recomputing the whole file would be paying twice. The
    /// reopened session is marked as **partial** and the commit checks
    /// the digest by rereading the staging --the verification is the same, it is
    /// paid once, on publishing--.
    fn reopen(
        root: PathBuf,
        gate: Arc<tokio::sync::Mutex<()>>,
        staging_path: PathBuf,
        declared: u64,
        hash_ledger: Arc<WriteHashLedger>,
    ) -> Result<Self, BlobError> {
        let file = std::fs::OpenOptions::new()
            .append(true)
            .open(&staging_path)
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        if let Err(error) = file.try_lock() {
            // The lock is the proof that the previous owner died:
            // a staging that another write has taken is NOT reopened.
            return Err(BlobError::Unavailable(match error {
                std::fs::TryLockError::WouldBlock => {
                    "the staging file is being written by another process".to_owned()
                }
                std::fs::TryLockError::Error(error) => error.to_string(),
            }));
        }
        let length = file
            .metadata()
            .map_err(|error| BlobError::Unavailable(error.to_string()))?
            .len();
        if length < declared {
            let _ = file.unlock();
            return Err(BlobError::Unavailable(format!(
                "the staging file holds {length} bytes and the journal declared {declared}"
            )));
        }
        if length > declared {
            // What the authority did not record is not published: it is trimmed
            // to the declared offset. These are the bytes of a dead writer
            // --it would not be alive, the lock prevents it-- that did not manage to
            // record its progress, or a duplicate that the CAS already burst.
            // The client resends them against the declared `Range`.
            file.set_len(declared)
                .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        }
        // The hasher is not recomputed here: a resume can happen on every
        // request and rereading the whole file would be paying twice.
        // The reopened session is marked as **partial** --`covers_all`
        // below-- and the commit checks the digest against the complete
        // staging, which is the same honest verification, only once,
        // on publishing.
        let file = tokio::fs::File::from_std(file);
        // The resumed session's PARTIAL hasher is a deliberate start too:
        // it is counted, and the commit will not trust it for identity
        // (the cold verification by stream is the honest check).
        hash_ledger.one_more_hasher();
        Ok(Self {
            root,
            gate,
            staging_path,
            file: Some(file),
            hasher: Sha256::new(),
            written: declared,
            open: true,
            durable: true,
            covers_all: false,
            hash_ledger,
        })
    }

    /// Closes the session and deletes the staging, publishing nothing.
    fn discard(&mut self) {
        self.open = false;
        self.file = None;
        let _ = std::fs::remove_file(&self.staging_path);
    }
}

impl Drop for FileBlobWriteSession {
    fn drop(&mut self) {
        if self.open && !self.durable {
            self.discard();
        }
    }
}

/// A native read in progress over a file (HSP-401).
///
/// The descriptor is opened once, at open, and it is the only source the
/// session has: it reads incrementally, in bounded parts, and it never
/// holds the blob whole. A file that ends before the promised length is a
/// length lie: `LengthMismatch`, and the session closes.
pub struct FileBlobReadSession {
    info: ReadSessionInfo,
    file: Option<tokio::fs::File>,
    /// How many bytes of the interval have been emitted.
    read: u64,
    open: bool,
}

impl FileBlobReadSession {
    /// Opens the session over the blob's file, with the verdicts taken
    /// before the first byte: existence, total length, interval bounds
    /// and the expected length.
    ///
    /// Crate-visible so the store's decorators (the hot cache of
    /// HSP-416) open sessions over their own copies with the SAME
    /// verdicts and the SAME session type; it is not part of the
    /// public contract.
    pub(crate) async fn open(
        digest: &ContentDigest,
        path: PathBuf,
        request: ReadRequest,
    ) -> Result<Self, BlobError> {
        let size = match tokio::fs::metadata(&path).await {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(BlobError::NotFound);
            }
            Err(error) => return Err(BlobError::Unavailable(error.to_string())),
        };
        if let Some(expected) = request.expected_length
            && expected != size
        {
            return Err(BlobError::LengthMismatch {
                expected,
                found: size,
            });
        }
        let (offset, length) = match request.range {
            Some(range) => {
                let available = size.saturating_sub(range.offset);
                if range.offset > size || range.length > available {
                    return Err(BlobError::LengthMismatch {
                        expected: range.length,
                        found: available,
                    });
                }
                (range.offset, range.length)
            }
            None => (0, size),
        };
        let mut file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            // The blob left between the metadata and the open: the same
            // verdict the metadata would have given a moment before.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(BlobError::NotFound);
            }
            Err(error) => return Err(BlobError::Unavailable(error.to_string())),
        };
        if offset > 0 {
            use tokio::io::AsyncSeekExt;
            file.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        }
        Ok(Self {
            info: ReadSessionInfo {
                digest: digest.clone(),
                total_length: size,
                offset,
                length,
            },
            file: Some(file),
            read: 0,
            open: true,
        })
    }

    /// Closes the session and releases the descriptor.
    fn close_the_file(&mut self) {
        self.open = false;
        self.file = None;
    }
}

#[async_trait::async_trait]
impl BlobReadSession for FileBlobReadSession {
    fn the_info(&self) -> &ReadSessionInfo {
        &self.info
    }

    async fn next_chunk(&mut self) -> Result<Option<Bytes>, BlobError> {
        if !self.open {
            return Err(BlobError::SessionClosed);
        }
        let wanted = (self.info.length - self.read).min(READ_CHUNK_BYTES as u64) as usize;
        if wanted == 0 {
            // Exhausted: the descriptor is not needed any more, and the
            // session keeps answering `None`, which is idempotent.
            self.file = None;
            return Ok(None);
        }
        use tokio::io::AsyncReadExt;
        let mut file = match self.file.take() {
            Some(file) => file,
            // An open session with bytes still owed and no descriptor is a
            // half state that must not exist: if it does, it is closed,
            // not guessed through.
            None => {
                self.open = false;
                return Err(BlobError::SessionClosed);
            }
        };
        let mut buffer = vec![0u8; wanted];
        let mut filled = 0usize;
        // A single read may come back short without anything missing: the
        // part is what the descriptor granted, not what the loop wanted.
        loop {
            match file.read(&mut buffer[filled..]).await {
                Ok(granted) if granted > 0 => filled += granted,
                // The file ended before the promised length: the range the
                // session declared does not exist as declared. It says how
                // much was served, it closes, and it never serves a half
                // interval.
                Ok(_) => {
                    self.open = false;
                    return Err(BlobError::LengthMismatch {
                        expected: self.info.length,
                        found: self.read,
                    });
                }
                Err(error) => {
                    self.open = false;
                    return Err(BlobError::Unavailable(error.to_string()));
                }
            }
            if filled == buffer.len() {
                break;
            }
        }
        buffer.truncate(filled);
        self.read += filled as u64;
        if self.read == self.info.length {
            // The interval is served whole: the descriptor is released and
            // the session stays open, answering `None`.
        } else {
            self.file = Some(file);
        }
        Ok(Some(Bytes::from(buffer)))
    }

    fn bytes_read(&self) -> u64 {
        self.read
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        self.close_the_file();
        Ok(())
    }
}

#[async_trait::async_trait]
impl BlobWriteSession for FileBlobWriteSession {
    async fn append(&mut self, chunk: &[u8]) -> Result<(), BlobError> {
        if !self.open {
            return Err(BlobError::SessionClosed);
        }
        let file = self.file.as_mut().ok_or(BlobError::SessionClosed)?;
        file.write_all(chunk)
            .await
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        self.hasher.update(chunk);
        self.written += chunk.len() as u64;
        Ok(())
    }

    async fn commit(&mut self, expectation: CommitExpectation) -> Result<ContentDigest, BlobError> {
        if !self.open {
            return Err(BlobError::SessionClosed);
        }
        // The algorithm has to be one this store knows how to compute:
        // otherwise what has been written cannot even be verified.
        if expectation.digest.algorithm != DigestAlgorithm::Sha256 {
            self.discard();
            return Err(BlobError::UnsupportedAlgorithm(
                expectation.digest.algorithm.to_string(),
            ));
        }

        // What is published is on disk, not in the system buffer.
        {
            let file = self.file.as_mut().ok_or(BlobError::SessionClosed)?;
            file.flush()
                .await
                .map_err(|error| BlobError::Unavailable(error.to_string()))?;
            file.sync_all()
                .await
                .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        }

        // The honest digest check. When the handle has passed through
        // all the bytes, the local hasher is the truth and there is no need to
        // read again. When the session was reopened cold --another
        // process wrote the first bytes--, the local hasher does NOT
        // cover them: comparing that partial digest against what was declared would give
        // a false `DigestMismatch` and abort a good upload. The staging
        // is then verified BY STREAM (HSP-406): one continuous read in
        // bounded chunks, the digest computed incrementally inside that
        // pass, and the length counted from the bytes actually read.
        // The staging is never collected whole into the process.
        let found = if self.covers_all {
            ContentDigest::sha256(hex_of(&self.hasher.finalize_reset()))
        } else {
            // The cold publication's verification hasher is a deliberate
            // start (HSP-414 AC4): counted, never hidden.
            self.hash_ledger.one_more_hasher();
            let (digest, streamed) = verify_the_staging_by_stream(&self.staging_path).await?;
            if streamed != self.written {
                self.discard();
                return Err(BlobError::LengthMismatch {
                    expected: self.written,
                    found: streamed,
                });
            }
            digest
        };

        // The length is checked against the declared one.
        if self.written != expectation.length {
            self.discard();
            return Err(BlobError::LengthMismatch {
                expected: expectation.length,
                found: self.written,
            });
        }
        // And the digest, against the declared one.
        if found != expectation.digest {
            self.discard();
            return Err(BlobError::DigestMismatch {
                expected: expectation.digest,
                found,
            });
        }

        let target = blob_path(&self.root, &found);
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        }

        // From here until publishing, the collector cannot delete anything:
        // what is looked at (the blob is there) remains true when acting.
        let gate = Arc::clone(&self.gate);
        let _barrier = gate.lock().await;

        // The same content is not stored twice: if the blob is already there,
        // the staging is thrown away and the same digest is returned. And its
        // date is renewed: reusing a blob is what tells the collector
        // that it is not an orphan even if the catalog does not see it yet.
        if target.exists() {
            touch(&target)?;
            self.discard();
            return Ok(found);
        }

        // The rename is atomic: a reader sees the whole blob or sees
        // nothing. It never sees half-written bytes.
        tokio::fs::rename(&self.staging_path, &target)
            .await
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        // The file keeps the date of its last part, which may be
        // earlier than the grace if the session was stopped: the publication
        // date is now's.
        touch(&target)?;
        // And the directory is synced, so that the rename survives
        // a power cut.
        if let Some(parent) = target.parent()
            && let Ok(directory) = tokio::fs::File::open(parent).await
        {
            let _ = directory.sync_all().await;
        }

        self.open = false;
        self.file = None;
        Ok(found)
    }

    async fn abort(&mut self) -> Result<(), BlobError> {
        if !self.open {
            return Ok(());
        }
        let outcome = std::fs::remove_file(&self.staging_path);
        self.open = false;
        self.file = None;
        match outcome {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(BlobError::Unavailable(error.to_string())),
        }
    }

    fn bytes_written(&self) -> u64 {
        self.written
    }

    fn the_digest(&self) -> ContentDigest {
        // The hasher is cloned so as not to consume it: the session can keep
        // writing, and the digest of what has been written so far has to
        // remain the same after the next part.
        ContentDigest::sha256(hex_of(&self.hasher.clone().finalize()))
    }

    fn the_staging_path(&self) -> Option<&Path> {
        Some(&self.staging_path)
    }

    /// The persistable handle: the path of the staging file.
    ///
    /// Another process sharing the disk can claim the exact write
    /// by this path, and the file mark --the `try_lock`--
    /// says whether the previous owner is still alive: there are not two writers of
    /// the same staging.
    fn the_staging_handle(&self) -> Option<String> {
        Some(self.staging_path.display().to_string())
    }

    /// The journal takes ownership of the staging: the handle's Drop no longer
    /// deletes it, its life cycle is decided by the journal.
    fn mark_durable(&mut self) {
        self.durable = true;
    }

    /// Releases the file **without deleting it**: closing the descriptor releases the
    /// advisory lock, and the journal's authority decides when the
    /// staging ceased to have an owner. It is the hand that changes replica.
    fn detach(&mut self) -> Result<(), BlobError> {
        self.open = false;
        self.file = None;
        Ok(())
    }

    /// A handle reopened cold has not again passed the first bytes
    /// through the hasher: its local digest is partial and the commit checks
    /// the complete file.
    fn the_digest_covers_all(&self) -> bool {
        self.covers_all
    }

    /// The staging file is durable byte by byte: releasing the handle --or
    /// the process dying-- loses no bytes, and the authority can
    /// declare everything written. What remains below is the system
    /// page: it is forced before declaring.
    async fn flush_durable(&mut self) -> Result<u64, BlobError> {
        let file = self.file.as_mut().ok_or(BlobError::SessionClosed)?;
        file.flush()
            .await
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        file.sync_all()
            .await
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        Ok(self.written)
    }
}

#[async_trait::async_trait]
impl BlobStore for FileBlobStore {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        let digest = ContentDigest::of_bytes(bytes);
        let length = bytes.len() as u64;

        // The same content is not stored twice. If the blob is already there,
        // at least it is checked that it is not a truncated leftover: the
        // complete verification of the stored content is a task for the
        // scrub, not for every write.
        let gate = Arc::clone(&self.gate);
        let barrier = gate.lock().await;
        if self.exists(&digest).await.unwrap_or(false) {
            match self.length(&digest).await {
                Ok(stored) if stored == length => {
                    touch(&self.the_path_of(&digest))?;
                    return Ok(digest);
                }
                Ok(stored) => {
                    return Err(BlobError::LengthMismatch {
                        expected: length,
                        found: stored,
                    });
                }
                Err(_) => { /* the normal path continues */ }
            }
        }

        // The barrier is released before writing: the commit takes it on
        // its own, and writing the bytes does not need to exclude anyone.
        drop(barrier);
        let mut session = self.begin().await?;
        session.append(bytes).await?;
        session
            .commit(CommitExpectation {
                digest: digest.clone(),
                length,
            })
            .await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        self.get_with(digest, ReadPolicy::Verify).await
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        Some(self)
    }

    fn conditional(&self) -> Option<&dyn ConditionalBlob> {
        Some(self)
    }

    fn the_write_hash_ledger(&self) -> Option<&WriteHashLedger> {
        Some(self.hash_ledger.as_ref())
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        match tokio::fs::metadata(self.the_path_of(digest)).await {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(BlobError::Unavailable(error.to_string())),
        }
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        let staging_dir = self.the_staging_dir();
        tokio::fs::create_dir_all(&staging_dir)
            .await
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        // The name is **its own** for this write: two producers of the
        // same content write to different files.
        let staging_path = staging_dir.join(format!("{}.part", new_session_id()));
        let file = tokio::fs::File::create(&staging_path)
            .await
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        // The file is locked while it is written: the lock is what
        // says that this write is **alive**, and what prevents another
        // process's cleanup from taking it from underneath. Without this, a
        // startup that finds the old file takes it and the upload
        // that had been writing for minutes fails on publishing.
        let std_file = match file.try_into_std() {
            Ok(std_file) => std_file,
            Err(file) => file.into_std().await,
        };
        std_file
            .try_lock()
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        let file = tokio::fs::File::from_std(std_file);
        // The session's hasher is the single owner of this upload's
        // identity digest (HSP-414 AC1): its start is counted, once.
        self.hash_ledger.one_more_hasher();
        Ok(Box::new(FileBlobWriteSession {
            root: self.root.clone(),
            gate: Arc::clone(&self.gate),
            staging_path,
            file: Some(file),
            hasher: Sha256::new(),
            written: 0,
            open: true,
            durable: false,
            covers_all: true,
            hash_ledger: Arc::clone(&self.hash_ledger),
        }))
    }

    /// Reopens a write in progress from the handle that a
    /// journal stored: the path of the staging file.
    ///
    /// Only one replica can have the file taken --the advisory
    /// lock of `begin`--. A resume that arrives after the death
    /// of the previous owner reclaims the lock and keeps writing where
    /// it left off; one that arrives while the owner lives, fails.
    async fn resume(
        &self,
        handle: &str,
        written: u64,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        let path = std::path::Path::new(handle);
        // The handle must be a staging of this store, not an
        // arbitrary path: everything that does not hang from the
        // store's own staging directory is rejected.
        let staging_dir = tokio::fs::canonicalize(self.the_staging_dir())
            .await
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        let canonical = tokio::fs::canonicalize(path)
            .await
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        if !canonical.starts_with(&staging_dir)
            || canonical.extension() != Some(std::ffi::OsStr::new("part"))
        {
            return Err(BlobError::Unavailable(
                "the session handle is not a staging file of this store".to_owned(),
            ));
        }
        let session = FileBlobWriteSession::reopen(
            self.root.clone(),
            Arc::clone(&self.gate),
            canonical,
            written,
            Arc::clone(&self.hash_ledger),
        )?;
        Ok(Box::new(session))
    }

    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        let bytes = match tokio::fs::read(self.the_path_of(digest)).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(BlobError::NotFound);
            }
            Err(error) => return Err(BlobError::Unavailable(error.to_string())),
        };
        if policy == ReadPolicy::Verify {
            let found = ContentDigest::of_bytes(&bytes);
            if found != *digest {
                return Err(BlobError::Corrupted {
                    expected: digest.clone(),
                    found,
                });
            }
        }
        Ok(bytes)
    }

    async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
        match tokio::fs::metadata(self.the_path_of(digest)).await {
            Ok(metadata) => Ok(metadata.len()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(BlobError::NotFound),
            Err(error) => Err(BlobError::Unavailable(error.to_string())),
        }
    }

    async fn age(&self, digest: &ContentDigest) -> Result<Option<Duration>, BlobError> {
        let unavailable = |error: std::io::Error| BlobError::Unavailable(error.to_string());
        match tokio::fs::metadata(self.the_path_of(digest)).await {
            Ok(metadata) => {
                let modified = metadata.modified().map_err(unavailable)?;
                Ok(Some(
                    SystemTime::now()
                        .duration_since(modified)
                        .unwrap_or(Duration::ZERO),
                ))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(BlobError::NotFound),
            Err(error) => Err(unavailable(error)),
        }
    }

    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let path = self.the_path_of(digest);
        let mut file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(BlobError::NotFound);
            }
            Err(error) => return Err(BlobError::Unavailable(error.to_string())),
        };
        // The range is requested in place: what is not wanted is skipped and
        // only the requested bytes are read. A store that read the whole file
        // to return 100 bytes of a gigabyte would be
        // obeying the client at the expense of everyone else.
        if offset > 0 {
            file.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        }
        // The buffer is reserved with what **there is**, not with what the
        // caller asks for: a range that does not fit in the file is not reserved,
        // it is said not to exist. Asking for a range of a gigabyte from a
        // one-kilobyte file cannot bring down the process over a
        // `vec![0; length]`.
        let size = file
            .metadata()
            .await
            .map_err(|error| BlobError::Unavailable(error.to_string()))?
            .len();
        let available = size.saturating_sub(offset);
        if offset > size || length > available {
            return Err(BlobError::LengthMismatch {
                expected: length,
                found: available,
            });
        }
        let mut bytes = vec![0u8; usize::try_from(length).unwrap_or(0)];
        // It is read until the buffer is full or the end of the file: a
        // single read may return less than requested without anything missing,
        // and a half range would be a range that is not the one
        // requested.
        let mut read = 0usize;
        while read < bytes.len() {
            let chunk = file
                .read(&mut bytes[read..])
                .await
                .map_err(|error| BlobError::Unavailable(error.to_string()))?;
            if chunk == 0 {
                break;
            }
            read += chunk;
        }
        if read as u64 != length {
            // The content is shorter than requested: the range does not exist.
            // It is said how much was read, so that whoever asked knows that
            // bytes are missing.
            return Err(BlobError::LengthMismatch {
                expected: length,
                found: read as u64,
            });
        }
        Ok(bytes)
    }

    /// The native read session of the file store: one descriptor, opened
    /// once, consumed incrementally (HSP-401).
    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        Ok(Box::new(
            FileBlobReadSession::open(digest, self.the_path_of(digest), request).await?,
        ))
    }

    /// The sidecar of the file store (HSP-417): a file under the
    /// `manifests/` directory of the store root, written atomically
    /// (staging name + rename) and private to the owner (0o600).
    async fn put_sidecar(&self, name: &str, bytes: &[u8]) -> Result<(), BlobError> {
        let path = self.the_sidecar_path(name)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        }
        // The write is atomic: a reader sees the whole sidecar or sees
        // nothing. The name of the write in progress is its own, and the
        // mode is owner-only: no group or other bit survives.
        let staging = format!("{}.{}-tmp", path.display(), new_session_id());
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staging)
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        use std::io::Write;
        let mut file = file;
        file.write_all(bytes)
            .and_then(|_| file.flush())
            .and_then(|_| file.sync_all())
            .map_err(|error| {
                let _ = std::fs::remove_file(&staging);
                BlobError::Unavailable(error.to_string())
            })?;
        drop(file);
        let _ = std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o600));
        tokio::fs::rename(&staging, &path).await.map_err(|error| {
            let _ = std::fs::remove_file(&staging);
            BlobError::Unavailable(error.to_string())
        })?;
        Ok(())
    }

    /// The sidecar of the file store, if it is there. What is not there
    /// is "no evidence", never a failure: the reads take the
    /// conservative route.
    async fn get_sidecar(&self, name: &str) -> Result<Option<Vec<u8>>, BlobError> {
        let path = self.the_sidecar_path(name)?;
        match tokio::fs::read(&path).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(BlobError::Unavailable(error.to_string())),
        }
    }

    /// The bounded read of the file store: the size of the file decides
    /// BEFORE the first byte whether anything is read at all, and the
    /// read itself never collects more than one byte past the bound, so
    /// a file that grows under the reader is refused, not truncated.
    async fn get_sidecar_bounded(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, BlobError> {
        let path = self.the_sidecar_path(name)?;
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(BlobError::Unavailable(error.to_string())),
        };
        let declared = file
            .metadata()
            .map_err(|error| BlobError::Unavailable(error.to_string()))?
            .len();
        if declared > max_bytes as u64 {
            return Err(BlobError::LengthMismatch {
                expected: max_bytes as u64,
                found: declared,
            });
        }
        use std::io::Read;
        // The reservation is the sidecar's declared size, and the take
        // is the ceiling: what arrives past either is a refusal, never
        // bytes.
        let mut bytes = Vec::with_capacity(declared as usize);
        file.take(max_bytes as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        if bytes.len() > max_bytes {
            return Err(BlobError::LengthMismatch {
                expected: max_bytes as u64,
                found: bytes.len() as u64,
            });
        }
        Ok(Some(bytes))
    }

    /// The sidecar dies with its content: the removal of what is not
    /// there is not an error.
    async fn remove_sidecar(&self, name: &str) -> Result<(), BlobError> {
        let path = self.the_sidecar_path(name)?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(BlobError::Unavailable(error.to_string())),
        }
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.get_with(digest, ReadPolicy::Verify).await.map(|_| ())
    }
}

/// The in-memory content store.
///
/// It is the one used in tests and fixture mode; the semantics are the
/// same as those of the on-disk store, including the digest check
/// on read.
///
/// The difference is that it **keeps the bytes in memory**, and that is
/// inherent to what it is: it serves for fixtures and tests, not for client
/// artifacts.
#[derive(Debug, Clone, Default)]
pub struct InMemoryBlobStore {
    blobs: Arc<std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>>,
    /// The sidecar objects (HSP-417): the same promise as the file
    /// store's `manifests/` directory, in memory.
    sidecars: Arc<std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>>,
    /// The write route's hasher ledger (HSP-414 AC4), shared with every
    /// session the store opens.
    hash_ledger: Arc<WriteHashLedger>,
}

impl InMemoryBlobStore {
    /// The store, empty.
    pub fn empty() -> Self {
        Self::default()
    }
}

/// A write in progress in the in-memory store.
///
/// It accumulates the bytes because that is what an in-memory store does; the
/// integrity guarantee is the same.
///
/// And the commit **stores**: the content enters the store with the same
/// digest as that of the on-disk store. A session that validates and does not store
/// would be a digest of nothing.
pub struct InMemoryBlobWriteSession {
    blobs: Arc<std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>>,
    bytes: Vec<u8>,
    hasher: Sha256,
    open: bool,
}

#[async_trait::async_trait]
impl BlobWriteSession for InMemoryBlobWriteSession {
    async fn append(&mut self, chunk: &[u8]) -> Result<(), BlobError> {
        if !self.open {
            return Err(BlobError::SessionClosed);
        }
        self.bytes.extend_from_slice(chunk);
        self.hasher.update(chunk);
        Ok(())
    }

    async fn commit(&mut self, expectation: CommitExpectation) -> Result<ContentDigest, BlobError> {
        if !self.open {
            return Err(BlobError::SessionClosed);
        }
        self.open = false;
        if expectation.digest.algorithm != DigestAlgorithm::Sha256 {
            return Err(BlobError::UnsupportedAlgorithm(
                expectation.digest.algorithm.to_string(),
            ));
        }
        let length = self.bytes.len() as u64;
        if length != expectation.length {
            return Err(BlobError::LengthMismatch {
                expected: expectation.length,
                found: length,
            });
        }
        let found = ContentDigest::sha256(hex_of(&self.hasher.finalize_reset()));
        if found != expectation.digest {
            return Err(BlobError::DigestMismatch {
                expected: expectation.digest,
                found,
            });
        }
        // And what has been validated is stored: the same content, with the
        // same digest, stored only once.
        let mut blobs = self.blobs.lock().expect("el almacén no está envenenado");
        blobs.insert(found.value.clone(), std::mem::take(&mut self.bytes));
        Ok(found)
    }

    async fn abort(&mut self) -> Result<(), BlobError> {
        self.open = false;
        self.bytes.clear();
        Ok(())
    }

    fn bytes_written(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn the_digest(&self) -> ContentDigest {
        ContentDigest::sha256(hex_of(&self.hasher.clone().finalize()))
    }

    fn the_staging_path(&self) -> Option<&Path> {
        None
    }
}

/// A native read in progress over the in-memory store (HSP-401).
///
/// The bytes already live in memory --that is inherent to what the store
/// is-- but the session serves them in **bounded** parts: every ask
/// clones at most [`READ_CHUNK_BYTES`], never the whole blob. It is the
/// strictly bounded alternative a fixture can honestly give, and it
/// answers the same verdicts the file store gives, with the same names.
pub struct InMemoryBlobReadSession {
    blobs: Arc<std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>>,
    info: ReadSessionInfo,
    read: u64,
    open: bool,
}

impl InMemoryBlobReadSession {
    /// Opens the session, with the verdicts taken before the first byte:
    /// existence, total length, interval bounds and the expected length.
    fn open(
        blobs: Arc<std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>>,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Self, BlobError> {
        let size = {
            let blobs = blobs.lock().expect("el almacén no está envenenado");
            blobs.get(&digest.value).ok_or(BlobError::NotFound)?.len() as u64
        };
        if let Some(expected) = request.expected_length
            && expected != size
        {
            return Err(BlobError::LengthMismatch {
                expected,
                found: size,
            });
        }
        let (offset, length) = match request.range {
            Some(range) => {
                let available = size.saturating_sub(range.offset);
                if range.offset > size || range.length > available {
                    return Err(BlobError::LengthMismatch {
                        expected: range.length,
                        found: available,
                    });
                }
                (range.offset, range.length)
            }
            None => (0, size),
        };
        Ok(Self {
            blobs,
            info: ReadSessionInfo {
                digest: digest.clone(),
                total_length: size,
                offset,
                length,
            },
            read: 0,
            open: true,
        })
    }
}

#[async_trait::async_trait]
impl BlobReadSession for InMemoryBlobReadSession {
    fn the_info(&self) -> &ReadSessionInfo {
        &self.info
    }

    async fn next_chunk(&mut self) -> Result<Option<Bytes>, BlobError> {
        if !self.open {
            return Err(BlobError::SessionClosed);
        }
        if self.read == self.info.length {
            return Ok(None);
        }
        // The part is cloned bounded and owned: the lock never crosses an
        // await, and the caller never holds the store's own bytes.
        let chunk = {
            let blobs = self.blobs.lock().expect("el almacén no está envenenado");
            let bytes = blobs
                .get(&self.info.digest.value)
                .ok_or(BlobError::NotFound)?;
            let start = self.info.offset + self.read;
            let end =
                start.saturating_add((self.info.length - self.read).min(READ_CHUNK_BYTES as u64));
            bytes[start as usize..end as usize].to_vec()
        };
        self.read += chunk.len() as u64;
        Ok(Some(Bytes::from(chunk)))
    }

    fn bytes_read(&self) -> u64 {
        self.read
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        self.open = false;
        Ok(())
    }
}

#[async_trait::async_trait]
impl BlobStore for InMemoryBlobStore {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        let digest = ContentDigest::of_bytes(bytes);
        let mut blobs = self.blobs.lock().expect("el almacén no está envenenado");
        // The same content is not stored twice: the key is the
        // digest.
        blobs.insert(digest.value.clone(), bytes.to_vec());
        Ok(digest)
    }

    fn the_write_hash_ledger(&self) -> Option<&WriteHashLedger> {
        Some(self.hash_ledger.as_ref())
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        let blobs = self.blobs.lock().expect("el almacén no está envenenado");
        let bytes = blobs
            .get(&digest.value.clone())
            .ok_or(BlobError::NotFound)?
            .clone();
        let found = ContentDigest::of_bytes(&bytes);
        if found != *digest {
            return Err(BlobError::Corrupted {
                expected: digest.clone(),
                found,
            });
        }
        Ok(bytes)
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        let blobs = self.blobs.lock().expect("el almacén no está envenenado");
        Ok(blobs.contains_key(&digest.value.clone()))
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        // The session's hasher is the single owner of this upload's
        // identity digest (HSP-414 AC1): its start is counted, once.
        self.hash_ledger.one_more_hasher();
        Ok(Box::new(InMemoryBlobWriteSession {
            blobs: Arc::clone(&self.blobs),
            bytes: Vec::new(),
            hasher: Sha256::new(),
            open: true,
        }))
    }

    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        let blobs = self.blobs.lock().expect("el almacén no está envenenado");
        let bytes = blobs
            .get(&digest.value.clone())
            .ok_or(BlobError::NotFound)?
            .clone();
        if policy == ReadPolicy::Verify {
            let found = ContentDigest::of_bytes(&bytes);
            if found != *digest {
                return Err(BlobError::Corrupted {
                    expected: digest.clone(),
                    found,
                });
            }
        }
        Ok(bytes)
    }

    async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
        let blobs = self.blobs.lock().expect("el almacén no está envenenado");
        let bytes = blobs
            .get(&digest.value.clone())
            .ok_or(BlobError::NotFound)?;
        Ok(bytes.len() as u64)
    }

    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        let blobs = self.blobs.lock().expect("el almacén no está envenenado");
        let bytes = blobs
            .get(&digest.value.clone())
            .ok_or(BlobError::NotFound)?;
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        let end = start.saturating_add(usize::try_from(length).unwrap_or(usize::MAX));
        if start > bytes.len() || end > bytes.len() {
            // The content is shorter than requested: the range does not exist.
            let found = bytes.len().saturating_sub(start) as u64;
            return Err(BlobError::LengthMismatch {
                expected: length,
                found,
            });
        }
        Ok(bytes[start..end].to_vec())
    }

    /// The native read session of the memory store: the strictly bounded
    /// alternative, with the same verdicts and the same names (HSP-401).
    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        Ok(Box::new(InMemoryBlobReadSession::open(
            Arc::clone(&self.blobs),
            digest,
            request,
        )?))
    }

    /// The sidecar of the memory store (HSP-417): the same convention as
    /// the file store, over an in-memory map.
    async fn put_sidecar(&self, name: &str, bytes: &[u8]) -> Result<(), BlobError> {
        if !is_a_sidecar_name(name) {
            return Err(BlobError::Unavailable(format!(
                "the sidecar name is not of this store: {name:?}"
            )));
        }
        let mut sidecars = self.sidecars.lock().expect("el almacén no está envenenado");
        sidecars.insert(name.to_owned(), bytes.to_vec());
        Ok(())
    }

    async fn get_sidecar(&self, name: &str) -> Result<Option<Vec<u8>>, BlobError> {
        let sidecars = self.sidecars.lock().expect("el almacén no está envenenado");
        Ok(sidecars.get(name).cloned())
    }

    /// The bounded read of the in-memory store: the bytes are already
    /// held, so the bound is a verdict on the length, taken before the
    /// copy leaves the store.
    async fn get_sidecar_bounded(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, BlobError> {
        let sidecars = self.sidecars.lock().expect("el almacén no está envenenado");
        match sidecars.get(name) {
            Some(bytes) if bytes.len() > max_bytes => Err(BlobError::LengthMismatch {
                expected: max_bytes as u64,
                found: bytes.len() as u64,
            }),
            Some(bytes) => Ok(Some(bytes.clone())),
            None => Ok(None),
        }
    }

    async fn remove_sidecar(&self, name: &str) -> Result<(), BlobError> {
        let mut sidecars = self.sidecars.lock().expect("el almacén no está envenenado");
        sidecars.remove(name);
        Ok(())
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.get_with(digest, ReadPolicy::Verify).await.map(|_| ())
    }
}

/// A write in progress that has been left on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagingEntry {
    /// Where the staging file is.
    pub path: PathBuf,
    /// How many bytes it has written.
    pub length: u64,
    /// How long it has been written.
    pub age: Duration,
}

/// Where a blob lives, within a root.
fn blob_path(root: &Path, digest: &ContentDigest) -> PathBuf {
    let hex = &digest.value;
    root.join(&hex[..2]).join(&hex[2..4]).join(hex)
}

/// A unique identifier for a write in progress.
///
/// It combines the process, the clock and a counter, so that two writes
/// **of the same** content, and even from different processes, never
/// share a staging file.
fn new_session_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos:x}-{counter:x}", std::process::id())
}

/// The hexadecimal of the bytes.
fn hex_of(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Verifies a staging file **by stream** (HSP-406).
///
/// One continuous read of the whole file in bounded chunks -- the same
/// bound a read session serves --, the SHA-256 computed incrementally
/// inside that pass, and the length counted from the bytes actually
/// read. The process never holds the staging whole: its memory does not
/// grow with the size of the artifact. The verdict travels with the
/// count, so the caller can name a staging shorter than the offset the
/// journal declared.
///
/// Returns `(digest, bytes_read)`.
async fn verify_the_staging_by_stream(path: &Path) -> Result<(ContentDigest, u64), BlobError> {
    use tokio::io::AsyncReadExt;
    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(error) => return Err(BlobError::Unavailable(error.to_string())),
    };
    let mut hasher = Sha256::new();
    let mut streamed = 0u64;
    let mut chunk = vec![0u8; READ_CHUNK_BYTES];
    loop {
        let granted = file
            .read(&mut chunk)
            .await
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        if granted == 0 {
            break;
        }
        hasher.update(&chunk[..granted]);
        streamed += granted as u64;
    }
    let digest = ContentDigest::sha256(hex_of(&hasher.finalize()));
    Ok((digest, streamed))
}

/// Renews the date of a blob: "it was used now".
///
/// It is the mark that the collector reads. If it cannot be written, the error
/// propagates: reusing a blob without leaving the mark is leaving the collector
/// free to delete it.
fn touch(path: &Path) -> Result<(), BlobError> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|error| BlobError::Unavailable(error.to_string()))?;
    file.set_modified(SystemTime::now())
        .map_err(|error| BlobError::Unavailable(error.to_string()))
}

/// The digest that the path of a blob says, if the path is that of one.
///
/// A blob is `<root>/<ab>/<cd>/<64 hex>`, with `ab` and `cd` the two pairs
/// of initial characters of the name. Anything else is not of this
/// store and is not listed.
fn digest_of_blob_file(prefix_a: &str, prefix_b: &str, name: &str) -> Option<ContentDigest> {
    let valid = name.len() == 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !valid || &name[..2] != prefix_a || &name[2..4] != prefix_b {
        return None;
    }
    Some(ContentDigest::sha256(name))
}

#[async_trait::async_trait]
impl BlobReclaim for FileBlobStore {
    async fn list_blobs(&self) -> Result<Vec<StoredBlob>, BlobError> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || {
            let unavailable = |error: std::io::Error| BlobError::Unavailable(error.to_string());
            let mut blobs = Vec::new();
            for first in std::fs::read_dir(&root).map_err(unavailable)? {
                let first = first.map_err(unavailable)?;
                let first_name = first.file_name().to_string_lossy().into_owned();
                if first_name.len() != 2 || !first.file_type().map_err(unavailable)?.is_dir() {
                    continue;
                }
                for second in std::fs::read_dir(first.path()).map_err(unavailable)? {
                    let second = second.map_err(unavailable)?;
                    let second_name = second.file_name().to_string_lossy().into_owned();
                    if second_name.len() != 2 || !second.file_type().map_err(unavailable)?.is_dir()
                    {
                        continue;
                    }
                    for file in std::fs::read_dir(second.path()).map_err(unavailable)? {
                        let file = file.map_err(unavailable)?;
                        let name = file.file_name().to_string_lossy().into_owned();
                        // First the shape of the name: a quarantine
                        // object (HSP-192) shares the shard but carries a
                        // suffix, and what is not an exact digest is not
                        // of this store: it is neither listed nor deleted.
                        if name.len() != 64
                            || !name
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                        {
                            continue;
                        }
                        let Some(digest) = digest_of_blob_file(&first_name, &second_name, &name)
                        else {
                            continue;
                        };
                        let metadata = match file.metadata() {
                            Ok(metadata) if metadata.is_file() => metadata,
                            Ok(_) => continue,
                            // It was deleted while it was being listed: it is no longer there.
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                                continue;
                            }
                            Err(error) => return Err(unavailable(error)),
                        };
                        // Without a date there is no age, and without age nothing can be
                        // decided: it is a failure, not a young blob.
                        let modified = metadata.modified().map_err(unavailable)?;
                        blobs.push(StoredBlob {
                            digest,
                            length: metadata.len(),
                            age: SystemTime::now()
                                .duration_since(modified)
                                .unwrap_or(Duration::ZERO),
                        });
                    }
                }
            }
            Ok(blobs)
        })
        .await
        .map_err(|error| BlobError::Unavailable(error.to_string()))?
    }

    async fn delete_if_older_than(
        &self,
        digest: &ContentDigest,
        grace: Duration,
    ) -> Result<Reclaimed, BlobError> {
        if digest.algorithm != DigestAlgorithm::Sha256 || digest.value.len() != 64 {
            return Err(BlobError::UnsupportedAlgorithm(
                digest.algorithm.to_string(),
            ));
        }
        let path = self.the_path_of(digest);
        let _barrier = self.gate.lock().await;
        let metadata = match tokio::fs::metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Already gone (a previous pass reclaimed it, or it
                // never landed): its sidecars are orphans now, so the
                // sweep runs here too -- still under the gate -- and
                // collects whatever an earlier pass left behind.
                self.remove_the_sidecars_of(digest).await;
                return Ok(Reclaimed::Gone);
            }
            Err(error) => return Err(BlobError::Unavailable(error.to_string())),
        };
        let modified = metadata
            .modified()
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        let age = SystemTime::now()
            .duration_since(modified)
            .unwrap_or(Duration::ZERO);
        if age < grace {
            return Ok(Reclaimed::Fresh);
        }
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {
                // The delete is synced with the directory: a power
                // cut does not resurrect a blob that was already considered deleted.
                if let Some(parent) = path.parent()
                    && let Ok(directory) = tokio::fs::File::open(parent).await
                {
                    let _ = directory.sync_all().await;
                }
                // Every sidecar dies with its content (HSP-417,
                // HSP-510): the standing table, superseded reseals
                // and the legacy slot are kept while the blob lives
                // and collected here, under the gate already held.
                // An isolated failure is NOT a failure of the reclaim
                // -- the blob is gone, the verdict stands --: an
                // orphan sidecar is fail-closed (evidence without
                // content refuses, and content without evidence takes
                // the strict route), `remove_sidecar` stays available
                // for reconciliation, and the next (`Gone`) pass
                // sweeps again.
                self.remove_the_sidecars_of(digest).await;
                Ok(Reclaimed::Deleted {
                    length: metadata.len(),
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.remove_the_sidecars_of(digest).await;
                Ok(Reclaimed::Gone)
            }
            Err(error) => Err(BlobError::Unavailable(error.to_string())),
        }
    }
}

/// The mark of a file version: the mtime in nanos and the size.
///
/// Two concurrent writes of different content produce different
/// marks; the rename does not touch the mark, so a quarantine or a
/// conditional delete under the barrier is atomic-safe.
fn file_marker(path_key: &str, metadata: &std::fs::Metadata) -> VersionMarker {
    let modified = metadata
        .modified()
        .unwrap_or(SystemTime::UNIX_EPOCH)
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_nanos();
    VersionMarker {
        key: path_key.to_string(),
        marker: format!("mtime:{modified}:len:{}", metadata.len()),
        length: metadata.len(),
    }
}

#[async_trait::async_trait]
impl crate::reclaim::ConditionalBlob for FileBlobStore {
    fn supports_conditional_delete(&self) -> bool {
        // The rename under the store barrier is atomic and does not touch
        // the mark: on a local POSIX an exact version can be deleted
        // without trampling another's rewrite.
        true
    }

    fn quarantine_key_of(&self, digest: &ContentDigest, run_id: &str) -> String {
        self.root
            .join("quarantine")
            .join(run_id)
            .join(&digest.value)
            .to_string_lossy()
            .into_owned()
    }

    async fn head_marker(
        &self,
        digest: &ContentDigest,
    ) -> Result<Option<VersionMarker>, BlobError> {
        let path = self.the_path_of(digest);
        let key = path.to_string_lossy().into_owned();
        let _barrier = self.gate.lock().await;
        match tokio::fs::metadata(&path).await {
            Ok(metadata) => Ok(Some(file_marker(&key, &metadata))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(BlobError::Unavailable(error.to_string())),
        }
    }

    async fn delete_if_untouched(
        &self,
        digest: &ContentDigest,
        marker: &VersionMarker,
    ) -> Result<ConditionalOutcome, BlobError> {
        if digest.algorithm != DigestAlgorithm::Sha256 || digest.value.len() != 64 {
            return Err(BlobError::UnsupportedAlgorithm(
                digest.algorithm.to_string(),
            ));
        }
        let path = self.the_path_of(digest);
        let _barrier = self.gate.lock().await;
        let metadata = match tokio::fs::metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Already gone (a previous pass reclaimed it, or it
                // never landed): its sidecars are orphans now, so the
                // sweep runs here too -- still under the gate -- as
                // `delete_if_older_than` does on its `Gone` route.
                self.remove_the_sidecars_of(digest).await;
                return Ok(ConditionalOutcome::Gone);
            }
            Err(error) => return Err(BlobError::Unavailable(error.to_string())),
        };
        // The condition is looked at with the barrier taken: it remains
        // true when deleting underneath.
        let current = file_marker(&path.to_string_lossy(), &metadata);
        if current.marker != marker.marker {
            return Ok(ConditionalOutcome::NotApplied);
        }
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {
                if let Some(parent) = path.parent()
                    && let Ok(directory) = tokio::fs::File::open(parent).await
                {
                    let _ = directory.sync_all().await;
                }
                // Every sidecar dies with its content (HSP-510):
                // the standing table, superseded reseals and the
                // legacy slot are collected here, under the gate
                // already held -- the same sweep
                // `delete_if_older_than` runs, so the fenced pass
                // that collects through this route leaves no orphan
                // evidence. Best effort, as there: an isolated
                // failure does not fail the reclaim, and the next
                // (`Gone`) pass sweeps again.
                self.remove_the_sidecars_of(digest).await;
                Ok(ConditionalOutcome::Applied {
                    length: metadata.len(),
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.remove_the_sidecars_of(digest).await;
                Ok(ConditionalOutcome::Gone)
            }
            Err(error) => Err(BlobError::Unavailable(error.to_string())),
        }
    }

    async fn quarantine_if_untouched(
        &self,
        digest: &ContentDigest,
        marker: &VersionMarker,
        quarantine_key: &str,
    ) -> Result<ConditionalOutcome, BlobError> {
        if digest.algorithm != DigestAlgorithm::Sha256 || digest.value.len() != 64 {
            return Err(BlobError::UnsupportedAlgorithm(
                digest.algorithm.to_string(),
            ));
        }
        let path = self.the_path_of(digest);
        let quarantine = std::path::Path::new(quarantine_key);
        let _barrier = self.gate.lock().await;
        let metadata = match tokio::fs::metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ConditionalOutcome::Gone);
            }
            Err(error) => return Err(BlobError::Unavailable(error.to_string())),
        };
        let current = file_marker(&path.to_string_lossy(), &metadata);
        if current.marker != marker.marker {
            return Ok(ConditionalOutcome::NotApplied);
        }
        // The quarantine is a NEW name, never the original key:
        // a rename under the barrier leaves the marked version readable
        // under the new name and frees the key for the publisher's
        // rewrite without a possible race.
        if let Some(parent) = quarantine.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        }
        match tokio::fs::rename(&path, quarantine).await {
            Ok(()) => Ok(ConditionalOutcome::Applied {
                length: metadata.len(),
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(ConditionalOutcome::Gone)
            }
            Err(error) => Err(BlobError::Unavailable(error.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The content of the test: distinguishable bytes, so that a wrong
    /// range is noticed.
    fn the_bytes() -> Vec<u8> {
        (0u8..=255).collect()
    }

    /// The sidecar namespace is the evidence's, and only its own
    /// (P3-b, HSP-417): a name under `manifests/` of safe components is
    /// a sidecar; anything else -- the blobs' own namespace in both
    /// stores' shapes, prefix look-alikes, escapes, empties and dot
    /// components -- is refused, so a future `put_sidecar` can never
    /// overwrite a real blob.
    #[test]
    fn the_sidecar_namespace_closes_the_blob_names_out() {
        // The convention itself: the manifest's own name, and any safe
        // name of the evidence namespace.
        let digest = ContentDigest::sha256("a".repeat(64));
        assert!(is_a_sidecar_name(&the_manifest_sidecar_name(&digest)));
        assert!(is_a_sidecar_name("manifests/evidence"));

        // The blobs' namespace, in both stores' shapes: closed.
        assert!(!is_a_sidecar_name("blobs/ab/cd/deadbeef"));
        assert!(!is_a_sidecar_name("ab/cd/deadbeef"));
        // Prefix look-alikes: closed.
        assert!(!is_a_sidecar_name("manifest"));
        assert!(!is_a_sidecar_name("manifestsX/abc"));
        assert!(!is_a_sidecar_name("manifests"));
        assert!(!is_a_sidecar_name("manifests/"));
        // Escapes and empties: closed.
        assert!(!is_a_sidecar_name(""));
        assert!(!is_a_sidecar_name("/absolute"));
        assert!(!is_a_sidecar_name("../escape"));
        assert!(!is_a_sidecar_name("manifests/.."));
        assert!(!is_a_sidecar_name("manifests/../blobs/ab/cd/deadbeef"));
        // Nested paths are not a convention of this store: closed.
        assert!(!is_a_sidecar_name("manifests/a/b"));
    }

    #[tokio::test]
    async fn the_range_read_returns_exactly_the_bytes_asked_for() {
        let bytes = the_bytes();
        let digest = ContentDigest::of_bytes(&bytes);
        let store = InMemoryBlobStore::empty();
        store.put(&bytes).await.expect("the content is stored");

        let range = store
            .read_range(&digest, 10, 5)
            .await
            .expect("the range is readable");
        assert_eq!(range, bytes[10..15]);
    }

    #[tokio::test]
    async fn the_range_read_says_when_the_content_is_shorter() {
        let bytes = the_bytes();
        let digest = ContentDigest::of_bytes(&bytes);
        let store = InMemoryBlobStore::empty();
        store.put(&bytes).await.expect("the content is stored");

        // A range that goes past the end is not a short range: it is a
        // range that does not exist, and the error says so.
        let error = store
            .read_range(&digest, 250, 10)
            .await
            .expect_err("the range does not exist");
        assert_eq!(
            error,
            BlobError::LengthMismatch {
                expected: 10,
                found: 6
            }
        );
    }

    #[tokio::test]
    async fn the_range_read_of_a_content_that_is_not_there_is_not_found() {
        let store = InMemoryBlobStore::empty();
        let digest = ContentDigest::of_bytes(b"nothing");
        let error = store
            .read_range(&digest, 0, 1)
            .await
            .expect_err("the content is not there");
        assert_eq!(error, BlobError::NotFound);
    }

    #[tokio::test]
    async fn the_range_read_of_the_file_store_matches_the_memory_one() {
        let bytes = the_bytes();
        let digest = ContentDigest::of_bytes(&bytes);
        let directory = tempfile::tempdir().expect("a temp dir");
        let store = FileBlobStore::new(directory.path()).expect("the store is usable");
        store.put(&bytes).await.expect("the content is stored");

        let range = store
            .read_range(&digest, 10, 5)
            .await
            .expect("the range is readable");
        assert_eq!(range, bytes[10..15]);

        let error = store
            .read_range(&digest, 250, 10)
            .await
            .expect_err("the range does not exist");
        assert_eq!(
            error,
            BlobError::LengthMismatch {
                expected: 10,
                found: 6
            }
        );
    }

    /// HSP-192, AC2: the version mark protects the one that was not seen.
    #[tokio::test]
    async fn a_conditional_delete_never_touches_an_unmarked_version() {
        let directory = tempfile::tempdir().expect("a temp dir");
        let store = FileBlobStore::new(directory.path()).expect("the store is usable");
        let bytes = b"orphan bytes".to_vec();
        let digest = ContentDigest::of_bytes(&bytes);
        store.put(&bytes).await.expect("the content is stored");

        let marker = store
            .conditional()
            .expect("the file store is conditional")
            .head_marker(&digest)
            .await
            .expect("head works")
            .expect("the blob is there");

        // Another version (the one a publisher would put after rewriting):
        // the condition is not met and NOTHING is touched.
        let stale = VersionMarker {
            marker: format!("{}-otro", marker.marker),
            ..marker.clone()
        };
        let outcome = store
            .conditional()
            .unwrap()
            .delete_if_untouched(&digest, &stale)
            .await
            .expect("the conditional delete answers");
        assert_eq!(outcome, ConditionalOutcome::NotApplied);
        assert!(
            store.exists(&digest).await.expect("exists"),
            "an unmarked version is never deleted"
        );

        // The marked version does get deleted.
        let outcome = store
            .conditional()
            .unwrap()
            .delete_if_untouched(&digest, &marker)
            .await
            .expect("the conditional delete answers");
        assert!(
            matches!(outcome, ConditionalOutcome::Applied { length } if length == 12),
            "the marked version is deleted: {outcome:?}"
        );
        assert!(!store.exists(&digest).await.expect("exists"));
    }

    /// HSP-192, AC2: the quarantine is versioned --new name, never a
    /// rewrite of the original key-- and leaves the bytes reconcilable.
    #[tokio::test]
    async fn a_quarantine_moves_the_marked_version_to_a_new_name() {
        let directory = tempfile::tempdir().expect("a temp dir");
        let store = FileBlobStore::new(directory.path()).expect("the store is usable");
        let bytes = b"marked version".to_vec();
        let digest = ContentDigest::of_bytes(&bytes);
        store.put(&bytes).await.expect("the content is stored");

        let marker = store
            .conditional()
            .unwrap()
            .head_marker(&digest)
            .await
            .expect("head works")
            .expect("the blob is there");
        let quarantine_key = directory
            .path()
            .join("quarantine")
            .join(format!("{}.gc-run-1", digest.value))
            .to_string_lossy()
            .into_owned();

        let outcome = store
            .conditional()
            .unwrap()
            .quarantine_if_untouched(&digest, &marker, &quarantine_key)
            .await
            .expect("the quarantine answers");
        assert!(
            matches!(outcome, ConditionalOutcome::Applied { length } if length == 14),
            "the marked version is quarantined: {outcome:?}"
        );

        // The original key was freed; the bytes live under the new
        // name, intact.
        assert!(!store.exists(&digest).await.expect("exists"));
        let moved = std::fs::read(&quarantine_key).expect("the quarantined bytes are there");
        assert_eq!(moved, bytes);

        // And list_blobs does not see them: what it does not recognize as its own is not
        // listed nor deleted. The quarantine belongs to reconciliation, not
        // to the census.
        let listed = store
            .reclaimer()
            .unwrap()
            .list_blobs()
            .await
            .expect("the census works");
        assert!(
            listed.iter().all(|blob| blob.digest != digest),
            "a quarantined name is not a live blob"
        );
    }
}
