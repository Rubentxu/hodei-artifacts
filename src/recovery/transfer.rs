//! The bounded transfers of maintenance (HSP-413).
//!
//! One rule shapes this module: maintenance moves content, it does not hold
//! it. A verification or a copy reads its source through **one continuous
//! read session** -- never the whole object collected by a `get`, never a
//! Range per block --, the SHA-256 is computed **incrementally** as the
//! chunks pass, and what is written travels through a write session whose
//! commit publishes only what matches. Memory does not grow with the size
//! of the content: a chunk is hashed, appended, and forgotten. The ceiling
//! of the transfer applies DURING every read, verifications included: bytes
//! that grow past it stop the read at once.
//!
//! The fallback belongs to the open, and to ONE kind of open: a store that
//! DECLARES no read sessions is answered by the store itself -- its own
//! verdict or verified read takes over, its contract, not ours --, and that
//! happens before a single byte is consumed or written anywhere. A store
//! that declares its sessions and fails an open anyway is having a
//! transient break: the break is typed for what it is and the transfer
//! fails; it is never degraded into a materialized read.
//! Mid-transfer there is no fallback: a source that breaks mid-stream is a
//! failure, never a re-route.

use std::time::{Duration, Instant};

use hodei_evidence::ContentDigest;
use hodei_hub::blob::ReadRequest;
use hodei_hub::{BlobError, BlobReadSession, BlobStore, BlobWriteSession};
use sha2::{Digest as _, Sha256};

/// The verdict of a verification made by streaming.
pub(crate) enum StreamVerdict {
    /// The bytes hash to the digest of their name.
    Sound,
    /// The bytes hash to another digest.
    Corrupt {
        /// The digest of the bytes that were found.
        found: ContentDigest,
    },
    /// There were no bytes.
    Absent,
    /// The bytes grew past the ceiling while the verdict was being made:
    /// the read stopped there, and nothing above the ceiling is judged.
    /// The size is a verdict of its own, never folded into corruption.
    Above {
        /// The ceiling that stopped the read.
        max: u64,
    },
}

/// The verdict of opening a maintenance read, typed so the caller never has
/// to guess which fallback is honest.
pub(crate) enum TheOpen {
    /// The store handed over its continuous read session.
    Streamed(Box<dyn BlobReadSession>),
    /// The store declares no read sessions: its own verified read is the
    /// contract, and the materialized transfer is allowed -- here, while
    /// nothing has been consumed or written anywhere, and nowhere else.
    ItsOwnRead,
    /// The store declares its sessions and the open says the content is not
    /// there: a verdict about the content, never a break.
    Absent,
    /// The store declares its sessions and the open failed anyway: a
    /// transient break. It never degrades the transfer to a materialized
    /// read; the caller fails with its own typed verdict.
    Transient(BlobError),
}

/// Opens a maintenance read: the ONE place a fallback may happen, and only
/// for the stores that declare they cannot stream. The store's own
/// declaration decides -- never the text of an error --, so a store that
/// declares its sessions and fails an open anyway is having a transient
/// break, and a transient break is typed as what it is.
pub(crate) async fn open_the_read(
    store: &dyn BlobStore,
    digest: &ContentDigest,
    request: ReadRequest,
) -> TheOpen {
    if !store.opens_read_sessions() {
        return TheOpen::ItsOwnRead;
    }
    match store.open_read(digest, request).await {
        Ok(session) => TheOpen::Streamed(session),
        Err(BlobError::NotFound) => TheOpen::Absent,
        Err(error) => TheOpen::Transient(error),
    }
}

/// Verifies a digest by streaming: one continuous read session, incremental
/// SHA-256, bounded memory -- the whole object is never collected in the
/// process.
///
/// The ceiling applies DURING the read, exactly as it does in a pump: bytes
/// that grow past it stop the verification at once with
/// [`StreamVerdict::Above`], so a store that lies about its length is
/// stopped by the same limit the metadata was checked against.
///
/// The verdicts of the session are taken before the first byte (HSP-401);
/// a source that breaks mid-stream fails with its own error, and the
/// verification stops: it is never retried through another route.
///
/// A store that DECLARES no read sessions is answered by the store itself
/// at open; the fallback in that case is the store's own verdict
/// (`verify`), which is the store's contract, not ours. A store that
/// declares its sessions and fails the open anyway is having a transient
/// break: the break is the answer, and nothing materializes behind it.
pub(crate) async fn verify_the_stream(
    store: &dyn BlobStore,
    digest: &ContentDigest,
    max_bytes: u64,
) -> Result<StreamVerdict, BlobError> {
    let mut session = match open_the_read(store, digest, ReadRequest::default()).await {
        TheOpen::Streamed(session) => session,
        TheOpen::ItsOwnRead => return the_store_verdict(store, digest).await,
        TheOpen::Absent => return Ok(StreamVerdict::Absent),
        TheOpen::Transient(error) => {
            tracing::debug!(
                %error,
                "the open of the verification broke: the break is the answer"
            );
            return Err(error);
        }
    };
    let mut hasher = Sha256::new();
    let mut bytes = 0u64;
    loop {
        match session.next_chunk().await {
            Ok(Some(chunk)) => {
                bytes += chunk.len() as u64;
                if bytes > max_bytes {
                    let _ = session.close().await;
                    return Ok(StreamVerdict::Above { max: max_bytes });
                }
                hasher.update(&chunk);
            }
            Ok(None) => break,
            Err(error) => {
                let _ = session.close().await;
                return Err(error);
            }
        }
    }
    let _ = session.close().await;
    let found = ContentDigest::sha256(hex_of(&hasher.finalize()));
    if &found == digest {
        Ok(StreamVerdict::Sound)
    } else {
        Ok(StreamVerdict::Corrupt { found })
    }
}

/// The store's own verdict, for the stores that do not open sessions.
async fn the_store_verdict(
    store: &dyn BlobStore,
    digest: &ContentDigest,
) -> Result<StreamVerdict, BlobError> {
    match store.verify(digest).await {
        Ok(()) => Ok(StreamVerdict::Sound),
        Err(BlobError::Corrupted { found, .. }) => Ok(StreamVerdict::Corrupt { found }),
        Err(BlobError::NotFound) => Ok(StreamVerdict::Absent),
        Err(error) => Err(error),
    }
}

/// What a pump moved.
pub(crate) struct Pumped {
    /// The bytes moved.
    pub bytes: u64,
}

/// Why a pump did not finish.
pub(crate) enum PumpFailure {
    /// The content grew past the ceiling while it was being read.
    TooLarge {
        /// The ceiling.
        max: u64,
    },
    /// The bytes do not hash to the digest that was asked for.
    Mismatch,
    /// A call to the source did not answer in time.
    SourceTimedOut,
    /// A call to the destination did not answer in time.
    DestinationTimedOut,
    /// The source failed.
    Source(BlobError),
    /// The destination failed.
    Destination(BlobError),
}

/// The family of a pump failure, kept apart on purpose: what may be retried
/// as it stands, what can never fit, and what is a verdict about the bytes.
/// No caller ever has to fold one into another.
pub(crate) enum FailureFamily {
    /// A call to a store did not answer or failed without a verdict about
    /// the bytes: the same transfer may be retried later.
    Transient,
    /// The content is above the ceiling: no wait and no retry make it fit.
    TooLarge,
    /// The bytes do not hash to the digest: a verdict about the content,
    /// and the transfer must never write it anywhere.
    Verification,
}

impl PumpFailure {
    /// The family this failure belongs to.
    pub(crate) fn the_family(&self) -> FailureFamily {
        match self {
            Self::TooLarge { .. } => FailureFamily::TooLarge,
            Self::Mismatch => FailureFamily::Verification,
            Self::SourceTimedOut
            | Self::DestinationTimedOut
            | Self::Source(_)
            | Self::Destination(_) => FailureFamily::Transient,
        }
    }
}

/// How the calls of a pump are bounded in time.
pub(crate) enum Bound {
    /// A fixed timeout per call.
    PerCall(Duration),
    /// A timeout per call, also cut by the deadline of the whole request.
    Until {
        /// The timeout of one call.
        per_call: Duration,
        /// When the whole request must end.
        deadline: Instant,
    },
}

/// Moves the content of a read session into a write session, hashing as it
/// goes: one continuous read, incremental SHA-256, bounded memory. The
/// bytes never pass through the process whole: every chunk is hashed,
/// appended, and forgotten.
///
/// The ceiling applies while reading: content that grows past it stops the
/// pump at once. The digest verdict is made here, over the bytes as they
/// pass: [`PumpFailure::Mismatch`] means nothing that does not hash to the
/// digest can ever be committed.
///
/// The pump does not abort the write session and does not commit it: the
/// caller owns both decisions (quarantine between pump and commit in the
/// repair, abort on any failure).
pub(crate) async fn pump(
    bound: &Bound,
    session: &mut dyn BlobReadSession,
    write: &mut dyn BlobWriteSession,
    digest: &ContentDigest,
    max_bytes: u64,
) -> Result<Pumped, PumpFailure> {
    let mut hasher = Sha256::new();
    let mut bytes = 0u64;
    loop {
        let chunk = match bounded(bound, session.next_chunk()).await {
            Ok(Ok(Some(chunk))) => chunk,
            Ok(Ok(None)) => break,
            Ok(Err(error)) => return Err(PumpFailure::Source(error)),
            Err(()) => return Err(PumpFailure::SourceTimedOut),
        };
        bytes += chunk.len() as u64;
        if bytes > max_bytes {
            return Err(PumpFailure::TooLarge { max: max_bytes });
        }
        hasher.update(&chunk);
        match bounded(bound, write.append(&chunk)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(PumpFailure::Destination(error)),
            Err(()) => return Err(PumpFailure::DestinationTimedOut),
        }
    }
    let found = ContentDigest::sha256(hex_of(&hasher.finalize()));
    if &found != digest {
        return Err(PumpFailure::Mismatch);
    }
    Ok(Pumped { bytes })
}

/// One call, bounded in time: a call that times out is `Err(())`, never a
/// success. The bound of a whole request cuts every call by its remaining
/// time, exactly as the per-call timeouts do.
async fn bounded<T>(bound: &Bound, call: impl std::future::Future<Output = T>) -> Result<T, ()> {
    match bound {
        Bound::PerCall(timeout) => tokio::time::timeout(*timeout, call).await.map_err(|_| ()),
        Bound::Until { per_call, deadline } => {
            let remaining = deadline.saturating_duration_since(Instant::now());
            tokio::time::timeout((*per_call).min(remaining), call)
                .await
                .map_err(|_| ())
        }
    }
}

/// Encodes bytes as lowercase hexadecimal, the encoding of a digest value.
fn hex_of(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}
