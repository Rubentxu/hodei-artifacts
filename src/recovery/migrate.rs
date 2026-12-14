//! Verified migration of blobs between two content backends (HSP-163, minimal
//! slice: copy and verify, never delete).
//!
//! A migration moves *copies*. The rules, none of them negotiable:
//!
//! - the **destination is the deployment's**, never the request's;
//! - the bytes are read from the origin and hashed **here**: bytes that do not
//!   hash to the digest are never written anywhere, so a damaged origin does
//!   not spread (the remedy is the repair, not the migration); they travel
//!   in ONE bounded transfer: a continuous read session, hashed
//!   incrementally into a write session of the destination -- the temporary
//!   staging --, never the whole object collected in process;
//! - after the destination stored them they are verified again by re-hashing
//!   what the destination holds, in ONE bounded read session under the same
//!   ceiling (the object is never collected in the process); only then is the
//!   digest reported `migrated`;
//! - the origin is **never written and never deleted** by a migration. There is
//!   no per-digest read switch in this slice, so deleting an origin copy would
//!   take the blob away from the very store that serves it. Retiring the origin
//!   is a separate, explicit step that this slice does not offer;
//! - a failure half way (the destination fails, the process dies) leaves the
//!   origin exactly as it was and at most a verified or absent destination copy:
//!   the next request finds what is verified (`already_present`) and finishes
//!   the rest, so repeating a migration is the same as running it once;
//! - the cost is bounded: blobs per request, bytes per blob, bytes per request
//!   (what does not fit is `deferred`, to be asked for again), at most
//!   [`MAX_CONCURRENT`] migrations at once and **one per account** (one account
//!   cannot hold every place), a timeout on every call and a **deadline on the
//!   whole request**: when it passes, what was done stays reported and what was
//!   not is `deferred` (the request fails closed and can be repeated);
//! - the garbage collection and the repair are untouched: nothing here deletes
//!   or quarantines, so a hold is irrelevant and a blob that the GC or a repair
//!   removes while it is being read is reported absent or corrupt, never copied.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hodei_evidence::ContentDigest;
use hodei_hub::blob::{BlobReadSession, BlobWriteSession, CommitExpectation, ReadRequest};
use hodei_hub::{BlobError, BlobStore};
use serde::Serialize;
use utoipa::ToSchema;

use super::transfer;

/// The most migrations that run at the same time.
pub const MAX_CONCURRENT: usize = 2;

/// The most blobs one request may name.
pub const MAX_BLOBS_PER_REQUEST: usize = 64;

/// How long a call to either store may take by default.
pub const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a whole request may hold its place by default.
pub const DEFAULT_DEADLINE: Duration = Duration::from_secs(300);

/// What happened to one digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Moved {
    /// The destination now holds the bytes and they hash to the digest.
    Migrated {
        /// The bytes copied.
        bytes: u64,
    },
    /// The destination already held verified bytes: nothing was read from the
    /// origin and nothing was written.
    AlreadyPresent,
    /// The origin holds no copy.
    SourceAbsent,
    /// The origin holds bytes that do not hash to the digest. Nothing was
    /// written to the destination.
    SourceCorrupt,
    /// The origin could not be read.
    SourceFailed,
    /// The blob is above the ceiling of one blob.
    TooLarge {
        /// The ceiling.
        max: u64,
    },
    /// The request already moved as many bytes as it may: ask again.
    Deferred,
    /// The destination already holds a copy that does not verify. It was left
    /// as it was.
    DestinationDamaged,
    /// The destination failed, or what it holds did not verify afterwards.
    DestinationFailed,
}

impl Moved {
    /// Whether the destination verifiably holds the digest afterwards.
    pub fn is_verified(&self) -> bool {
        matches!(self, Self::Migrated { .. } | Self::AlreadyPresent)
    }
}

/// One entry of the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[schema(as = MigrationEntry)]
pub struct Entry {
    /// The content, `sha256:<hex>`.
    pub digest: String,
    /// What happened to it.
    #[serde(flatten)]
    pub moved: Moved,
}

/// What a migration did, digest by digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct MigrationReport {
    /// One entry per digest asked for, in the order asked.
    pub entries: Vec<Entry>,
    /// Digests copied and verified by this request.
    pub migrated: usize,
    /// Digests that were already verified in the destination.
    pub already_present: usize,
    /// Digests that are not verified in the destination after this request.
    pub pending: usize,
    /// Bytes copied by this request.
    pub bytes_copied: u64,
    /// Always `true`: a migration never deletes or writes the origin.
    pub source_retained: bool,
    /// Whether the deadline of the request passed: what was not done is
    /// `deferred`.
    pub deadline_exceeded: bool,
    /// How long it took, in milliseconds.
    pub elapsed_ms: u64,
}

/// Why a migration did not start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MigrateError {
    /// More digests than one request may name.
    #[error("a request may name at most {max} digests")]
    TooMany {
        /// The ceiling.
        max: usize,
    },
    /// The migrations that may run at once are running, or this account already
    /// has one.
    #[error("too many migrations are running")]
    Busy,
    /// The migration task itself failed.
    #[error("the migration failed")]
    Failed,
}

/// The migration of blobs from one store to another.
pub struct Migrator {
    source: Arc<dyn BlobStore>,
    destination: Arc<dyn BlobStore>,
    max_blob_bytes: u64,
    max_request_bytes: u64,
    io_timeout: Duration,
    deadline: Duration,
    permits: Arc<tokio::sync::Semaphore>,
    accounts: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// The joint budget's maintenance class, when the deployment shares it:
    /// one turn and the streaming window of the transfer, so maintenance
    /// moves inside its share and never displaces interactive traffic.
    budget: Option<crate::upload_budget::UploadBudget>,
}

/// The place of one migration: one of the global places and the only one its
/// account may hold. Both come back when it is dropped.
pub struct Reservation {
    _permit: tokio::sync::OwnedSemaphorePermit,
    accounts: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    account: String,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Ok(mut accounts) = self.accounts.lock() {
            accounts.remove(&self.account);
        }
    }
}

impl Migrator {
    /// A migrator from `source` to `destination`, moving no blob above
    /// `max_blob_bytes` and no more than `max_request_bytes` per request.
    pub fn new(
        source: Arc<dyn BlobStore>,
        destination: Arc<dyn BlobStore>,
        max_blob_bytes: u64,
        max_request_bytes: u64,
    ) -> Self {
        Self {
            source,
            destination,
            max_blob_bytes,
            max_request_bytes,
            io_timeout: DEFAULT_IO_TIMEOUT,
            deadline: DEFAULT_DEADLINE,
            permits: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT)),
            accounts: Arc::default(),
            budget: None,
        }
    }

    /// The same migrator with another timeout for each call to a store.
    pub fn with_io_timeout(mut self, io_timeout: Duration) -> Self {
        self.io_timeout = io_timeout;
        self
    }

    /// The same migrator drawing the joint budget's MAINTENANCE class for
    /// every transfer: one turn and the streaming window of the read. A
    /// transfer the class cannot admit is `deferred`, to be asked for
    /// again.
    pub fn with_maintenance_budget(mut self, budget: crate::upload_budget::UploadBudget) -> Self {
        self.budget = Some(budget);
        self
    }

    /// The same migrator with another deadline for a whole request.
    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    /// Takes a place for `account`, or says there is none: one migration per
    /// account and [`MAX_CONCURRENT`] overall. The place is held until the
    /// reservation is dropped.
    pub fn reserve(&self, account: &str) -> Result<Reservation, MigrateError> {
        let mut accounts = self.accounts.lock().map_err(|_| MigrateError::Failed)?;
        if accounts.contains(account) {
            return Err(MigrateError::Busy);
        }
        let permit = self
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| MigrateError::Busy)?;
        accounts.insert(account.to_string());
        Ok(Reservation {
            _permit: permit,
            accounts: self.accounts.clone(),
            account: account.to_string(),
        })
    }

    /// Migrates `digests` (duplicates are dropped, order is kept) under a
    /// place taken with [`Self::reserve`].
    ///
    /// The caller runs this in a task of its own (the handler does) so that a
    /// client that hangs up neither leaves the work half reported nor keeps the
    /// place: the stores only ever publish whole, verified blobs and the place
    /// is returned when the reservation is dropped.
    pub async fn migrate(
        &self,
        _place: &Reservation,
        digests: &[ContentDigest],
    ) -> Result<MigrationReport, MigrateError> {
        let mut unique: Vec<ContentDigest> = Vec::with_capacity(digests.len());
        for digest in digests {
            if !unique.contains(digest) {
                unique.push(digest.clone());
            }
        }
        if unique.len() > MAX_BLOBS_PER_REQUEST {
            return Err(MigrateError::TooMany {
                max: MAX_BLOBS_PER_REQUEST,
            });
        }
        let run = Run {
            source: self.source.clone(),
            destination: self.destination.clone(),
            max_blob_bytes: self.max_blob_bytes,
            max_request_bytes: self.max_request_bytes,
            io_timeout: self.io_timeout,
            deadline: Instant::now() + self.deadline,
            budget: self.budget.clone(),
        };
        Ok(run.go(&unique).await)
    }

    /// The ceiling on the bytes of one blob.
    pub fn max_blob_bytes(&self) -> u64 {
        self.max_blob_bytes
    }
}

impl MigrationReport {
    fn of(
        entries: Vec<Entry>,
        bytes_copied: u64,
        deadline_exceeded: bool,
        elapsed: Duration,
    ) -> Self {
        let migrated = entries
            .iter()
            .filter(|e| matches!(e.moved, Moved::Migrated { .. }))
            .count();
        let already_present = entries
            .iter()
            .filter(|e| e.moved == Moved::AlreadyPresent)
            .count();
        let pending = entries.iter().filter(|e| !e.moved.is_verified()).count();
        Self {
            entries,
            migrated,
            already_present,
            pending,
            bytes_copied,
            source_retained: true,
            deadline_exceeded,
            elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        }
    }
}

struct Run {
    source: Arc<dyn BlobStore>,
    destination: Arc<dyn BlobStore>,
    max_blob_bytes: u64,
    max_request_bytes: u64,
    io_timeout: Duration,
    deadline: Instant,
    budget: Option<crate::upload_budget::UploadBudget>,
}

impl Run {
    /// One call to a store, bounded in time: a call that times out is a
    /// failure of that store, never a success.
    async fn io<T>(
        &self,
        call: impl Future<Output = Result<T, BlobError>>,
    ) -> Result<T, BlobError> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        tokio::time::timeout(self.io_timeout.min(remaining), call)
            .await
            .unwrap_or_else(|_| Err(BlobError::Unavailable("the call timed out".to_string())))
    }

    async fn go(&self, digests: &[ContentDigest]) -> MigrationReport {
        let started = Instant::now();
        let mut copied = 0u64;
        let mut exceeded = false;
        let mut entries = Vec::with_capacity(digests.len());
        for digest in digests {
            // Past the deadline nothing else is started: it is reported
            // `deferred` and asked for again.
            exceeded = exceeded || Instant::now() >= self.deadline;
            let moved = if exceeded {
                Moved::Deferred
            } else {
                self.one(digest, &mut copied).await
            };
            entries.push(Entry {
                digest: digest.to_string(),
                moved,
            });
        }
        // A call cut short by the deadline is also a deadline hit.
        exceeded = exceeded
            || (Instant::now() >= self.deadline && entries.iter().any(|e| !e.moved.is_verified()));
        MigrationReport::of(entries, copied, exceeded, started.elapsed())
    }

    async fn one(&self, digest: &ContentDigest, copied: &mut u64) -> Moved {
        // The ceiling precedes EVERY verification: the size is metadata,
        // and it bounds the rest. A destination copy above the ceiling is
        // refused before a single byte of it is read or judged.
        let destination_holds = match self.io(self.destination.length(digest)).await {
            Ok(length) if length > self.max_blob_bytes => {
                return Moved::TooLarge {
                    max: self.max_blob_bytes,
                };
            }
            Ok(_) => true,
            Err(BlobError::NotFound) => false,
            Err(BlobError::Corrupted { .. } | BlobError::LengthMismatch { .. }) => {
                return Moved::DestinationDamaged;
            }
            Err(error) => {
                tracing::error!(%error, "the destination could not be measured");
                return Moved::DestinationFailed;
            }
        };

        // The maintenance class admits the transfer before any byte moves:
        // one turn and the streaming window, inside the share, never
        // displacing interactive traffic. What the class cannot admit is
        // asked for again.
        let _maintenance = match &self.budget {
            Some(budget) => match budget
                .acquire_maintenance(hodei_hub::blob::READ_CHUNK_BYTES)
                .await
            {
                Ok(lease) => Some(lease),
                Err(refusal) => {
                    tracing::info!(%refusal, "the maintenance class did not admit the transfer");
                    return Moved::Deferred;
                }
            },
            None => None,
        };

        // What the destination already verifies is not copied again. The
        // verdict is made by the common bounded session -- never by a
        // whole-object read --, under the ceiling above.
        if destination_holds {
            match self
                .io(transfer::verify_the_stream(
                    self.destination.as_ref(),
                    digest,
                    self.max_blob_bytes,
                ))
                .await
            {
                Ok(transfer::StreamVerdict::Sound) => return Moved::AlreadyPresent,
                Ok(transfer::StreamVerdict::Corrupt { .. }) => return Moved::DestinationDamaged,
                Ok(transfer::StreamVerdict::Above { max }) => {
                    return Moved::TooLarge { max };
                }
                Ok(transfer::StreamVerdict::Absent) => {}
                Err(BlobError::NotFound) => {}
                Err(BlobError::Corrupted { .. } | BlobError::LengthMismatch { .. }) => {
                    return Moved::DestinationDamaged;
                }
                Err(error) => {
                    tracing::error!(%error, "the destination could not be checked");
                    return Moved::DestinationFailed;
                }
            }
        }

        let length = match self.io(self.source.length(digest)).await {
            Ok(length) => length,
            Err(BlobError::NotFound) => return Moved::SourceAbsent,
            Err(BlobError::Corrupted { .. } | BlobError::LengthMismatch { .. }) => {
                return Moved::SourceCorrupt;
            }
            Err(error) => {
                tracing::error!(%error, "the origin could not be measured");
                return Moved::SourceFailed;
            }
        };
        if length > self.max_blob_bytes {
            return Moved::TooLarge {
                max: self.max_blob_bytes,
            };
        }
        if copied.saturating_add(length) > self.max_request_bytes {
            return Moved::Deferred;
        }

        // The transfer: the bytes come from the origin through
        // ONE continuous read session into a write session of the
        // destination, hashed here as they pass. The write session is the
        // temporary staging: the commit publishes only what matches, and
        // every failure before the commit aborts the staging -- no partial
        // reference ever remains.
        //
        // The fallback belongs to the open, and only to the open of a
        // store that DECLARES no sessions: its own verified read takes
        // over, exactly as before. A store that declares its sessions and
        // fails the open anyway is having a transient break: the break is
        // the typed answer, and nothing degrades to a materialized read.
        let opened = self
            .io(async {
                Ok(transfer::open_the_read(
                    self.source.as_ref(),
                    digest,
                    ReadRequest {
                        range: None,
                        expected_length: Some(length),
                    },
                )
                .await)
            })
            .await;
        let mut session = match opened {
            Ok(transfer::TheOpen::Streamed(session)) => session,
            Ok(transfer::TheOpen::ItsOwnRead) => {
                return self.one_materialized(digest, copied).await;
            }
            Ok(transfer::TheOpen::Absent) => return Moved::SourceAbsent,
            Ok(transfer::TheOpen::Transient(error)) => {
                tracing::debug!(
                    %error,
                    "the open of the origin broke: the break is the answer"
                );
                return Moved::SourceFailed;
            }
            Err(error) => {
                tracing::error!(%error, "the open of the origin was cut short");
                return Moved::SourceFailed;
            }
        };

        let write_opened = self.io(self.destination.begin_declared(digest)).await;
        let mut write = match write_opened {
            Ok(write) => write,
            Err(error) => {
                let _ = session.close().await;
                tracing::error!(%error, "the destination could not stage the bytes");
                return Moved::DestinationFailed;
            }
        };

        let moved = self
            .pump_then_publish(digest, &mut *session, &mut *write, copied)
            .await;
        if !matches!(moved, Moved::Migrated { .. }) {
            // Nothing was published: the staging dies with the failure.
            let _ = write.abort().await;
        }
        let _ = session.close().await;
        moved
    }

    /// The heart of the bounded transfer: pump the origin into the write
    /// session of the destination, publish with the commit, and read the
    /// copy back. Every failure leaves the staging aborted and the origin
    /// untouched: a migration never deletes or writes the origin, and never
    /// publishes what it has not verified.
    async fn pump_then_publish(
        &self,
        digest: &ContentDigest,
        session: &mut dyn BlobReadSession,
        write: &mut dyn BlobWriteSession,
        copied: &mut u64,
    ) -> Moved {
        let bound = transfer::Bound::Until {
            per_call: self.io_timeout,
            deadline: self.deadline,
        };
        let pumped = match transfer::pump(&bound, session, write, digest, self.max_blob_bytes).await
        {
            Ok(pumped) => pumped,
            // The ceiling that applies while reading keeps the name the
            // materialized transfer gave it: the origin lied about its
            // length, and a lying origin is corrupt.
            Err(transfer::PumpFailure::TooLarge { .. }) => return Moved::SourceCorrupt,
            // The only check that matters, made here and not delegated to
            // the origin: nothing that does not hash to the digest is ever
            // written.
            Err(transfer::PumpFailure::Mismatch) => return Moved::SourceCorrupt,
            Err(transfer::PumpFailure::Source(BlobError::NotFound)) => {
                return Moved::SourceAbsent;
            }
            Err(transfer::PumpFailure::Source(
                BlobError::Corrupted { .. } | BlobError::LengthMismatch { .. },
            )) => return Moved::SourceCorrupt,
            Err(transfer::PumpFailure::SourceTimedOut) | Err(transfer::PumpFailure::Source(_)) => {
                tracing::error!("the origin could not be read");
                return Moved::SourceFailed;
            }
            Err(transfer::PumpFailure::DestinationTimedOut)
            | Err(transfer::PumpFailure::Destination(_)) => {
                tracing::error!("the destination could not take the bytes");
                return Moved::DestinationFailed;
            }
        };

        // The publication: the commit publishes exactly what matches the
        // digest and the length, under the destination's rules.
        match self
            .io(write.commit(CommitExpectation {
                digest: digest.clone(),
                length: pumped.bytes,
            }))
            .await
        {
            Ok(stored) if &stored == digest => {}
            Ok(_) => return Moved::DestinationFailed,
            Err(error) => {
                tracing::error!(%error, "the destination could not store the bytes");
                return Moved::DestinationFailed;
            }
        }
        // A copy that is not read back is a claim, not a fact. The readback
        // is bounded: the bytes are hashed as they pass and the ceiling
        // stops the read while it runs.
        if let Err(outcome) = self.readback(digest).await {
            return outcome;
        }
        *copied += pumped.bytes;
        Moved::Migrated {
            bytes: pumped.bytes,
        }
    }

    /// Reads the copy back and judges it BY BYTES: one continuous read
    /// session, incremental hash, and the ceiling applied while the bytes
    /// pass -- the object is never collected in the process.
    ///
    /// The verdicts keep their names and none of them is a success in
    /// disguise: a copy that does not hash to the digest is damaged, a copy
    /// that is not there is a failure, and a copy that grows past the
    /// ceiling is the ceiling's own verdict.
    async fn readback(&self, digest: &ContentDigest) -> Result<(), Moved> {
        match self
            .io(transfer::verify_the_stream(
                self.destination.as_ref(),
                digest,
                self.max_blob_bytes,
            ))
            .await
        {
            Ok(transfer::StreamVerdict::Sound) => Ok(()),
            Ok(transfer::StreamVerdict::Corrupt { .. }) => Err(Moved::DestinationDamaged),
            Ok(transfer::StreamVerdict::Absent) => Err(Moved::DestinationFailed),
            Ok(transfer::StreamVerdict::Above { max }) => Err(Moved::TooLarge { max }),
            Err(BlobError::NotFound) => Err(Moved::DestinationFailed),
            Err(BlobError::Corrupted { .. } | BlobError::LengthMismatch { .. }) => {
                Err(Moved::DestinationDamaged)
            }
            Err(error) => {
                tracing::error!(%error, "the destination could not be read back");
                Err(Moved::DestinationFailed)
            }
        }
    }

    /// The materialized transfer: the origin's own verified read takes over
    /// for the stores that do not open a session. It is the transfer of
    /// HSP-163 exactly as it was: the bytes come whole from the origin, are
    /// hashed here, and nothing is written until they match.
    async fn one_materialized(&self, digest: &ContentDigest, copied: &mut u64) -> Moved {
        let bytes = match self.io(self.source.get(digest)).await {
            Ok(bytes) => bytes,
            Err(BlobError::NotFound) => return Moved::SourceAbsent,
            Err(BlobError::Corrupted { .. } | BlobError::LengthMismatch { .. }) => {
                return Moved::SourceCorrupt;
            }
            Err(error) => {
                tracing::error!(%error, "the origin could not be read");
                return Moved::SourceFailed;
            }
        };
        // The only check that matters, made here and not delegated to the
        // origin: nothing that does not hash to the digest is ever written.
        if bytes.len() as u64 > self.max_blob_bytes || &ContentDigest::of_bytes(&bytes) != digest {
            return Moved::SourceCorrupt;
        }

        match self.io(self.destination.put(&bytes)).await {
            Ok(stored) if &stored == digest => {}
            Ok(_) => return Moved::DestinationFailed,
            Err(error) => {
                tracing::error!(%error, "the destination could not store the bytes");
                return Moved::DestinationFailed;
            }
        }
        // A copy that is not read back is a claim, not a fact. The readback
        // is bounded like every other: the bytes are hashed as they pass.
        if let Err(outcome) = self.readback(digest).await {
            return outcome;
        }
        *copied += bytes.len() as u64;
        Moved::Migrated {
            bytes: bytes.len() as u64,
        }
    }
}
