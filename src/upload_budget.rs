//! Global memory and concurrency budgets for package uploads (npm and PyPI).
//!
//! Package registries receive large client uploads over two very different
//! wire formats:
//!
//! - **PyPI** (`multipart/form-data`): streams the distribution file straight
//!   into CAS staging (`BlobWriteSession`), so its in-process RAM footprint is
//!   bounded by its metadata fields plus a small streaming buffer, independent
//!   of artifact size.
//! - **npm** (`application/json` with base64 `_attachments`): carries the
//!   tarball encoded inside a JSON object where keys may arrive in any order.
//!   Even with zero-copy borrowed base64 decoding, one upload temporarily holds
//!   both the wire body and the decoded tarball in RAM before writing to CAS.
//!
//! Without a process-wide budget, concurrent uploads can multiply peak RSS
//! without bound. [`UploadBudget`] enforces:
//!
//! 1. **Per-request separation** between metadata bytes (`max_metadata_bytes`)
//!    and decoded artifact bytes (`max_payload_bytes`).
//! 2. **Global concurrency slots** (`max_concurrent_uploads`) and **global
//!    in-flight byte permits** (`max_in_flight_bytes`) backed by FIFO-fair
//!    Tokio semaphores.
//! 3. **Deadlock-free single-phase acquisition**: every request acquires its
//!    concurrency slot and its peak byte reservation up front in one fixed
//!    order (`slots` then `bytes`) and never re-acquires while holding permits.
//! 4. **Bounded backpressure and fail-closed rejection**: waiting past
//!    `acquire_timeout` fails closed with [`UploadBudgetRefusal::Saturated`]
//!    (`503 Service Unavailable` + `Retry-After`). A single request whose
//!    minimum need exceeds the entire global budget fails immediately with
//!    [`UploadBudgetRefusal::ExceedsBudget`] (`413 Payload Too Large`).
//! 5. **RAII cleanup**: dropping an [`UploadLease`] on completion, error,
//!    panic, or client cancellation immediately returns all held permits, and
//!    [`UploadLease::release_bytes`] lets handlers shrink their reservation as
//!    intermediate buffers are freed.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Default per-request metadata cap: 256 KiB.
pub const DEFAULT_MAX_METADATA_BYTES: usize = 256 * 1024;

/// Default global in-flight RAM budget across concurrent uploads: 128 MiB.
///
/// Accommodates a single 50 MiB npm upload under `config/dgraph.toml` (~117 MiB
/// peak wire + decoded) while strictly bounding concurrent burst RSS.
pub const DEFAULT_MAX_IN_FLIGHT_BYTES: usize = 128 * 1024 * 1024;

/// Default maximum number of concurrent npm/PyPI upload requests in flight.
pub const DEFAULT_MAX_CONCURRENT_UPLOADS: usize = 16;

/// Default backpressure wait window before failing closed: 5 seconds.
pub const DEFAULT_ACQUIRE_TIMEOUT_MS: u64 = 5_000;

/// Default `Retry-After` hint, in seconds, when the global budget is saturated.
pub const DEFAULT_RETRY_AFTER_SECS: u64 = 1;

/// Transport slack for PyPI multipart boundaries and MIME headers on top of
/// `max_payload_bytes + max_metadata_bytes`.
pub const PYPI_ENVELOPE_SLACK: usize = 64 * 1024;

/// JSON framing slack for npm publish envelopes (`_attachments` wrapper keys
/// and punctuation) on top of `base64(max_payload_bytes) + max_metadata_bytes`.
pub const NPM_ENVELOPE_SLACK: usize = 1024;

/// Validated runtime limits of an [`UploadBudget`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadBudgetLimits {
    /// Maximum metadata bytes per upload request.
    pub max_metadata_bytes: usize,
    /// Maximum decoded artifact payload bytes per upload request.
    pub max_payload_bytes: usize,
    /// Maximum global in-flight RAM bytes across concurrent uploads.
    pub max_in_flight_bytes: usize,
    /// Maximum concurrent npm/PyPI uploads in flight across the deployment.
    pub max_concurrent_uploads: usize,
    /// Backpressure wait window before failing closed (`Duration::ZERO` = try-acquire).
    pub acquire_timeout: Duration,
    /// `Retry-After` seconds advertised on saturation.
    pub retry_after_secs: u64,
}

impl UploadBudgetLimits {
    /// Default limits for a given server `max_body_size`.
    pub fn for_body_limit(max_body_size: usize) -> Self {
        let max_payload_bytes = max_body_size.max(1);
        Self {
            max_metadata_bytes: DEFAULT_MAX_METADATA_BYTES,
            max_payload_bytes,
            max_in_flight_bytes: DEFAULT_MAX_IN_FLIGHT_BYTES,
            max_concurrent_uploads: DEFAULT_MAX_CONCURRENT_UPLOADS,
            acquire_timeout: Duration::from_millis(DEFAULT_ACQUIRE_TIMEOUT_MS),
            retry_after_secs: DEFAULT_RETRY_AFTER_SECS,
        }
    }
}

/// Why the global upload budget refused admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadBudgetRefusal {
    /// A single request requires more memory than the entire configured global
    /// budget; retrying cannot make it fit (`413 Payload Too Large`).
    ExceedsBudget,
    /// Global concurrency or memory budget stayed exhausted past the
    /// backpressure wait window (`503 Service Unavailable` + `Retry-After`).
    Saturated { retry_after_secs: u64 },
}

impl std::fmt::Display for UploadBudgetRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ExceedsBudget => {
                formatter.write_str("the upload exceeds the server's in-flight memory budget")
            }
            Self::Saturated { .. } => {
                formatter.write_str("the upload capacity is temporarily saturated; retry later")
            }
        }
    }
}

impl std::error::Error for UploadBudgetRefusal {}

/// The key of a validation verdict (HSP-388 REV-03): the digest of the bytes,
/// the version of the validator that judged them, and the identity the
/// validator expected. The three travel together on purpose: an archive with
/// another digest, a validation policy of another version, or another
/// expected identity is **another key**, and never inherits a recorded mark.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ValidationKey {
    /// The lowercase hex digest of the validated bytes.
    pub digest: String,
    /// The version of the validator that produced the verdict.
    pub validator: String,
    /// The identity the validation expected (`package@version` and the like).
    pub identity: String,
}

/// The ceiling of recorded verdicts. The registry is a mark of "these exact
/// bytes were already validated for this validator and identity", not a
/// cache of content: a cap keeps the budget bounded by construction.
pub const MAX_VALIDATION_VERDICTS: usize = 4_096;

/// How much of a full registry one overflow evicts: an eighth of the cap,
/// the oldest recorded verdicts first (HSP-395). A burst of fresh verdicts
/// churns a bounded slice per overflow instead of forgetting the whole
/// registry at once — the wholesale emptying produced a burst of
/// revalidation right after every cap.
pub const VERDICT_EVICT_SLICE: usize = MAX_VALIDATION_VERDICTS / 8;

/// The settled outcome of a validation flight (HSP-395).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidationOutcome {
    /// The bytes passed the structural validation: the verdict is
    /// recorded under the flight's key.
    Validated,
    /// The bytes failed it: nobody serves them, and every follower
    /// answers its own consumer without re-validating.
    Rejected,
    /// The leader died before settling — the request that owned the
    /// validation was cancelled. The outcome is unknown and the flight
    /// must be led again.
    Abandoned,
}

/// One in-flight structural validation, shared by every consumer that
/// asked for the same [`ValidationKey`] while it ran (HSP-395).
#[derive(Debug, Default)]
struct ValidationFlight {
    /// Wakes the followers when the leader settles.
    notified: tokio::sync::Notify,
    /// The settled outcome, written exactly once by the leader.
    outcome: std::sync::Mutex<Option<ValidationOutcome>>,
}

impl ValidationFlight {
    /// Settles the flight: the first settlement wins, the followers wake.
    fn settle(&self, outcome: ValidationOutcome) {
        let mut slot = self
            .outcome
            .lock()
            .expect("the flight outcome is never poisoned past a panic-free lock");
        if slot.is_none() {
            *slot = Some(outcome);
        }
        self.notified.notify_waiters();
    }

    /// The settled verdict of the flight.
    async fn the_verdict(&self) -> ValidationOutcome {
        loop {
            // The `Notified` future is created while the outcome is held:
            // a settlement that lands between the check and the wait
            // cannot be missed.
            let notified = {
                let slot = self
                    .outcome
                    .lock()
                    .expect("the flight outcome is never poisoned past a panic-free lock");
                if let Some(outcome) = *slot {
                    return outcome;
                }
                self.notified.notified()
            };
            notified.await;
        }
    }
}

/// The recorded verdicts and the flights that produce them, behind one
/// lock: a consumer's admission is one atomic fact — the verdict is
/// already recorded, a flight is live, or this consumer leads one.
#[derive(Debug, Default)]
struct ValidationRegistry {
    /// The recorded successful verdicts, bounded by
    /// [`MAX_VALIDATION_VERDICTS`].
    verdicts: std::collections::HashSet<ValidationKey>,
    /// The verdicts in recording order: the bounded eviction evicts the
    /// oldest slice, never the whole registry.
    order: std::collections::VecDeque<ValidationKey>,
    /// The validations currently in flight, one per key.
    flights: std::collections::HashMap<ValidationKey, Arc<ValidationFlight>>,
}

/// How a consumer joins the validation flight of a [`ValidationKey`]
/// (HSP-395): the three roles the singleflight hands out.
#[derive(Debug)]
pub enum ValidationJoin {
    /// The verdict is already recorded: nothing to validate.
    Recorded,
    /// A live flight exists for the key: follow it and collect its
    /// settled verdict instead of re-validating the same bytes.
    Followed(ValidationFollower),
    /// No verdict and no flight: this consumer leads the validation and
    /// owes the flight its settlement.
    Led(ValidationLeader),
}

/// The consumer that owns a validation flight: it runs the structural
/// validation and owes the flight its settled outcome — success,
/// refusal, or, dropped without settling (its request was cancelled
/// mid-validation), an [`ValidationOutcome::Abandoned`] that wakes the
/// followers and frees the key for whoever follows.
#[derive(Debug)]
pub struct ValidationLeader {
    budget: UploadBudget,
    key: ValidationKey,
    flight: Arc<ValidationFlight>,
    settled: bool,
}

impl ValidationLeader {
    /// Settles the flight. On success the verdict is recorded under the
    /// key — bounded eviction included — and every follower wakes with
    /// it; on refusal the followers wake with the refusal and nothing
    /// is recorded.
    pub fn settle(mut self, validated: bool) {
        self.settled = true;
        if validated {
            self.budget.record_validation(self.key.clone());
        }
        let outcome = if validated {
            ValidationOutcome::Validated
        } else {
            ValidationOutcome::Rejected
        };
        self.budget.settle_flight(&self.key, &self.flight, outcome);
    }
}

impl Drop for ValidationLeader {
    fn drop(&mut self) {
        if !self.settled {
            self.budget
                .settle_flight(&self.key, &self.flight, ValidationOutcome::Abandoned);
        }
    }
}

/// A consumer that joined a live flight: it waits for the leader's
/// settled verdict, and the leader's work is the only validation it
/// pays for.
#[derive(Debug)]
pub struct ValidationFollower {
    flight: Arc<ValidationFlight>,
}

impl ValidationFollower {
    /// The settled verdict of the flight this follower followed.
    pub async fn the_verdict(self) -> ValidationOutcome {
        self.flight.the_verdict().await
    }
}

/// Shared process-wide upload memory and concurrency gate.
#[derive(Debug, Clone)]
pub struct UploadBudget {
    limits: UploadBudgetLimits,
    slots: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    validations: Arc<std::sync::Mutex<ValidationRegistry>>,
}

impl UploadBudget {
    /// Creates a new budget enforcing `limits`.
    ///
    /// # Panics
    ///
    /// Panics if `max_concurrent_uploads == 0`, `max_in_flight_bytes == 0`, or
    /// `max_in_flight_bytes > u32::MAX as usize`. All configurations validated
    /// through [`crate::config::UploadBudgetConfig::validate`] uphold these
    /// invariants.
    pub fn new(limits: UploadBudgetLimits) -> Self {
        assert!(
            limits.max_concurrent_uploads > 0,
            "max_concurrent_uploads must be greater than zero"
        );
        assert!(
            limits.max_in_flight_bytes > 0 && limits.max_in_flight_bytes <= u32::MAX as usize,
            "max_in_flight_bytes must be between 1 and u32::MAX"
        );
        Self {
            slots: Arc::new(Semaphore::new(limits.max_concurrent_uploads)),
            bytes: Arc::new(Semaphore::new(limits.max_in_flight_bytes)),
            validations: Arc::new(std::sync::Mutex::new(ValidationRegistry::default())),
            limits,
        }
    }

    /// Default budget anchored to `max_body_size`.
    pub fn for_body_limit(max_body_size: usize) -> Self {
        Self::new(UploadBudgetLimits::for_body_limit(max_body_size))
    }

    /// Returns a copy of this budget with `max_payload_bytes` adjusted to `limit`.
    ///
    /// Used when tests adjust `AppState::with_body_limit` without configuring a
    /// separate `UploadBudgetConfig`.
    pub fn with_payload_limit(&self, limit: usize) -> Self {
        let mut limits = self.limits.clone();
        limits.max_payload_bytes = limit.max(1);
        Self::new(limits)
    }

    /// The validated limits of this budget.
    pub fn limits(&self) -> &UploadBudgetLimits {
        &self.limits
    }

    /// Per-request cap on metadata bytes.
    pub fn max_metadata_bytes(&self) -> usize {
        self.limits.max_metadata_bytes
    }

    /// Per-request cap on decoded artifact payload bytes.
    pub fn max_payload_bytes(&self) -> usize {
        self.limits.max_payload_bytes
    }

    /// Global in-flight RAM cap, in bytes.
    pub fn max_in_flight_bytes(&self) -> usize {
        self.limits.max_in_flight_bytes
    }

    /// Currently available global byte permits (for tests and diagnostics).
    pub fn available_bytes(&self) -> usize {
        self.bytes.available_permits()
    }

    /// Currently available global concurrency slots (for tests and diagnostics).
    pub fn available_slots(&self) -> usize {
        self.slots.available_permits()
    }

    /// Transport body limit for the PyPI multipart route (`DefaultBodyLimit`).
    pub fn pypi_transport_limit(&self) -> usize {
        self.limits
            .max_payload_bytes
            .saturating_add(self.limits.max_metadata_bytes)
            .saturating_add(PYPI_ENVELOPE_SLACK)
    }

    /// RAM reservation for a streaming PyPI upload.
    ///
    /// Because the distribution file is streamed directly into CAS staging,
    /// RAM usage is bounded by `max_metadata_bytes`, not the artifact size.
    pub fn pypi_memory_need(&self, content_length: Option<usize>) -> usize {
        let ceiling = self
            .limits
            .max_metadata_bytes
            .min(self.limits.max_in_flight_bytes);
        match content_length {
            Some(length) => length.max(1).min(ceiling),
            None => ceiling,
        }
    }

    /// Maximum standard base64 character length for `max_payload_bytes`.
    pub fn npm_max_base64_len(&self) -> usize {
        self.limits.max_payload_bytes.div_ceil(3).saturating_mul(4)
    }

    /// Maximum HTTP wire body size accepted by `PUT /npm/{repo}/{name}`.
    pub fn npm_wire_limit(&self) -> usize {
        self.npm_max_base64_len()
            .saturating_add(self.limits.max_metadata_bytes)
            .saturating_add(NPM_ENVELOPE_SLACK)
    }

    /// Peak RAM estimate for an npm publish body of `wire_bytes`.
    ///
    /// With zero-copy borrowed base64 decoding (`visit_borrowed_str`), peak RAM
    /// during parsing is the raw wire buffer (`wire_bytes`) plus the decoded
    /// tarball (`<= min(max_payload_bytes, floor(wire_bytes * 3 / 4) + 3)`),
    /// without allocating a second copy of the base64 string.
    pub fn npm_peak_memory_estimate(&self, wire_bytes: usize) -> usize {
        let decoded_upper = (wire_bytes / 4)
            .saturating_mul(3)
            .saturating_add(3)
            .min(self.limits.max_payload_bytes);
        wire_bytes.saturating_add(decoded_upper)
    }

    /// Whether these bytes were already validated by this validator version
    /// for this expected identity (HSP-388 REV-03).
    ///
    /// Only **successes** are recorded, and only against the exact
    /// [`ValidationKey`]: the digest, the validator version and the expected
    /// identity. A tampered archive carries another digest, a validation
    /// policy change bumps the validator version, an archive served for
    /// another identity is another key — none of them can inherit a mark.
    /// The trust admission and the authorization are **not** part of this
    /// registry: they are judged per request, never cached here.
    pub fn the_validation_verdict(&self, key: &ValidationKey) -> bool {
        self.validations
            .lock()
            .expect("the verdict registry is never poisoned past a panic-free lock")
            .verdicts
            .contains(key)
    }

    /// Records a successful validation verdict under `key`.
    ///
    /// Past the cap the registry evicts a **bounded** oldest slice
    /// ([`VERDICT_EVICT_SLICE`], HSP-395): a burst of fresh verdicts
    /// churns a slice per overflow and never empties the registry
    /// wholesale.
    pub fn record_validation(&self, key: ValidationKey) {
        let mut registry = self
            .validations
            .lock()
            .expect("the verdict registry is never poisoned past a panic-free lock");
        if registry.verdicts.len() >= MAX_VALIDATION_VERDICTS {
            for _ in 0..VERDICT_EVICT_SLICE {
                if let Some(oldest) = registry.order.pop_front() {
                    registry.verdicts.remove(&oldest);
                }
            }
        }
        if registry.verdicts.insert(key.clone()) {
            registry.order.push_back(key);
        }
    }

    /// How many verdicts are recorded (tests and diagnostics).
    pub fn recorded_verdicts(&self) -> usize {
        self.validations
            .lock()
            .expect("the verdict registry is never poisoned past a panic-free lock")
            .verdicts
            .len()
    }

    /// Joins the validation flight of `key` as a singleflight (HSP-395).
    ///
    /// The admission is one atomic fact behind the registry's lock: a
    /// recorded verdict answers at once
    /// ([`ValidationJoin::Recorded`]), a live flight is joined
    /// ([`ValidationJoin::Followed`]) and the first consumer that finds
    /// neither leads it ([`ValidationJoin::Led`]). Ten consumers asking
    /// for the same ZIP put **one** structural validation in the air;
    /// the other nine wait for its settled verdict instead of paying
    /// nine more validations with the budget's CPU.
    ///
    /// A leader owes the flight a settlement — success, refusal, or,
    /// when it is dropped without settling (its request was cancelled
    /// mid-validation), an [`ValidationOutcome::Abandoned`] that wakes
    /// the followers and frees the key for whoever follows.
    pub fn the_validation_flight(&self, key: &ValidationKey) -> ValidationJoin {
        let mut registry = self
            .validations
            .lock()
            .expect("the verdict registry is never poisoned past a panic-free lock");
        if registry.verdicts.contains(key) {
            return ValidationJoin::Recorded;
        }
        if let Some(flight) = registry.flights.get(key) {
            return ValidationJoin::Followed(ValidationFollower {
                flight: Arc::clone(flight),
            });
        }
        let flight = Arc::new(ValidationFlight::default());
        registry.flights.insert(key.clone(), Arc::clone(&flight));
        ValidationJoin::Led(ValidationLeader {
            budget: self.clone(),
            key: key.clone(),
            flight,
            settled: false,
        })
    }

    /// Settles the flight a leader led, freeing its key: the entry goes
    /// only while it is still this flight — an abandoned one may already
    /// have been replaced by the successor that re-led it.
    fn settle_flight(
        &self,
        key: &ValidationKey,
        flight: &Arc<ValidationFlight>,
        outcome: ValidationOutcome,
    ) {
        let mut registry = self
            .validations
            .lock()
            .expect("the verdict registry is never poisoned past a panic-free lock");
        if registry
            .flights
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, flight))
        {
            registry.flights.remove(key);
        }
        flight.settle(outcome);
    }

    /// Acquires one concurrency slot and `bytes_needed` memory permits in strict
    /// deadlock-free order (`slots` then `bytes`).
    pub async fn acquire(&self, bytes_needed: usize) -> Result<UploadLease, UploadBudgetRefusal> {
        if bytes_needed > self.limits.max_in_flight_bytes {
            return Err(UploadBudgetRefusal::ExceedsBudget);
        }
        let permits =
            u32::try_from(bytes_needed).map_err(|_| UploadBudgetRefusal::ExceedsBudget)?;
        let retry_after_secs = self.limits.retry_after_secs;

        if self.limits.acquire_timeout.is_zero() {
            let slot = Arc::clone(&self.slots)
                .try_acquire_owned()
                .map_err(|_| UploadBudgetRefusal::Saturated { retry_after_secs })?;
            let bytes = if permits > 0 {
                let permit = Arc::clone(&self.bytes)
                    .try_acquire_many_owned(permits)
                    .map_err(|_| UploadBudgetRefusal::Saturated { retry_after_secs })?;
                Some(permit)
            } else {
                None
            };
            return Ok(UploadLease { _slot: slot, bytes });
        }

        let deadline = Instant::now() + self.limits.acquire_timeout;
        let slot =
            acquire_with_deadline(Arc::clone(&self.slots), 1, deadline, retry_after_secs).await?;
        let bytes = if permits > 0 {
            let permit =
                acquire_with_deadline(Arc::clone(&self.bytes), permits, deadline, retry_after_secs)
                    .await?;
            Some(permit)
        } else {
            None
        };
        Ok(UploadLease { _slot: slot, bytes })
    }
}

async fn acquire_with_deadline(
    semaphore: Arc<Semaphore>,
    permits: u32,
    deadline: Instant,
    retry_after_secs: u64,
) -> Result<OwnedSemaphorePermit, UploadBudgetRefusal> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return semaphore
            .try_acquire_many_owned(permits)
            .map_err(|_| UploadBudgetRefusal::Saturated { retry_after_secs });
    }
    match tokio::time::timeout(remaining, semaphore.acquire_many_owned(permits)).await {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(_)) | Err(_) => Err(UploadBudgetRefusal::Saturated { retry_after_secs }),
    }
}

/// Runs CPU-bound work on a blocking worker with the byte reservation living
/// **inside** the worker (HSP-388 REV-03).
///
/// The lease and the buffer travel into the worker's thread and come back out
/// with the result: while the CPU-bound work runs, the reservation it needs
/// is held even if the request that spawned it is cancelled — the cancelled
/// future dies, the worker (and with it the lease and the bytes it reserves)
/// runs until it finishes, and only then the permits return. On success the
/// caller gets the work's outcome, the buffer back (to serve, without a
/// second read) and the lease (to hold or release as it goes on).
///
/// On a worker panic the lease and the buffer die inside the panicking
/// worker, the budget is whole again, and the panic surfaces as the
/// [`tokio::task::JoinError`] of the await.
pub async fn with_lease_on_worker<T, B>(
    lease: UploadLease,
    buffer: B,
    work: impl FnOnce(&B) -> T + Send + 'static,
) -> Result<(T, B, UploadLease), tokio::task::JoinError>
where
    B: Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let produced = work(&buffer);
        (produced, buffer, lease)
    })
    .await
}

/// RAII reservation of one upload concurrency slot and a slice of global RAM.
///
/// Dropping the lease (on normal exit, error, panic, or mid-flight future
/// cancellation) immediately returns both the concurrency slot and every
/// remaining byte permit.
#[derive(Debug)]
pub struct UploadLease {
    _slot: OwnedSemaphorePermit,
    bytes: Option<OwnedSemaphorePermit>,
}

impl UploadLease {
    /// Bytes currently reserved by this lease.
    pub fn reserved_bytes(&self) -> usize {
        self.bytes
            .as_ref()
            .map_or(0, OwnedSemaphorePermit::num_permits)
    }

    /// Releases `amount` bytes back to the global budget early, waking waiting
    /// uploads as soon as an intermediate buffer is dropped.
    pub fn release_bytes(&mut self, amount: usize) {
        if amount == 0 {
            return;
        }
        let Some(permit) = self.bytes.as_mut() else {
            return;
        };
        let held = permit.num_permits();
        if amount >= held {
            self.bytes = None;
        } else if let Some(released) = permit.split(amount) {
            drop(released);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tight_budget(max_in_flight_bytes: usize, max_concurrent_uploads: usize) -> UploadBudget {
        UploadBudget::new(UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 4096,
            max_in_flight_bytes,
            max_concurrent_uploads,
            acquire_timeout: Duration::ZERO,
            retry_after_secs: 2,
        })
    }

    #[tokio::test]
    async fn single_request_above_global_budget_fails_immediately_with_exceeds_budget() {
        let budget = UploadBudget::new(UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 4096,
            max_in_flight_bytes: 2048,
            max_concurrent_uploads: 4,
            acquire_timeout: Duration::from_secs(30),
            retry_after_secs: 1,
        });
        let start = Instant::now();
        let err = budget.acquire(4096).await.expect_err("must reject");
        assert_eq!(err, UploadBudgetRefusal::ExceedsBudget);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "must fail fast without waiting on the semaphore"
        );
        assert_eq!(budget.available_bytes(), 2048);
        assert_eq!(budget.available_slots(), 4);
    }

    #[tokio::test]
    async fn byte_and_slot_saturation_fail_closed_and_release_on_drop() {
        let budget = tight_budget(1000, 2);
        let mut first = budget.acquire(700).await.expect("first fits");
        assert_eq!(budget.available_bytes(), 300);
        assert_eq!(budget.available_slots(), 1);

        // Second needs 500 > 300 available: saturated, and must not leak slot.
        let err = budget.acquire(500).await.expect_err("bytes saturated");
        assert_eq!(
            err,
            UploadBudgetRefusal::Saturated {
                retry_after_secs: 2
            }
        );
        assert_eq!(budget.available_bytes(), 300);
        assert_eq!(budget.available_slots(), 1);

        // Partial early release frees 400 bytes -> 700 available.
        first.release_bytes(400);
        assert_eq!(first.reserved_bytes(), 300);
        assert_eq!(budget.available_bytes(), 700);

        let second = budget.acquire(500).await.expect("now fits");
        assert_eq!(budget.available_bytes(), 200);
        assert_eq!(budget.available_slots(), 0);

        // Third hits concurrency slot cap even though 200 bytes remain.
        let err = budget.acquire(100).await.expect_err("slots saturated");
        assert_eq!(
            err,
            UploadBudgetRefusal::Saturated {
                retry_after_secs: 2
            }
        );

        drop(first);
        drop(second);
        assert_eq!(budget.available_bytes(), 1000);
        assert_eq!(budget.available_slots(), 2);
    }

    #[tokio::test]
    async fn backpressure_waits_and_admits_once_prior_lease_releases() {
        let budget = Arc::new(UploadBudget::new(UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 4096,
            max_in_flight_bytes: 1000,
            max_concurrent_uploads: 4,
            acquire_timeout: Duration::from_secs(2),
            retry_after_secs: 1,
        }));
        let held = budget.acquire(800).await.expect("initial");
        let waiter_budget = Arc::clone(&budget);
        let waiter = tokio::spawn(async move { waiter_budget.acquire(800).await });

        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(held);

        let admitted = waiter
            .await
            .expect("task joined")
            .expect("admitted after release");
        assert_eq!(admitted.reserved_bytes(), 800);
        drop(admitted);
        assert_eq!(budget.available_bytes(), 1000);
        assert_eq!(budget.available_slots(), 4);
    }

    #[tokio::test]
    async fn cancelled_waiter_returns_slot_without_leaking() {
        let budget = Arc::new(UploadBudget::new(UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 4096,
            max_in_flight_bytes: 1000,
            max_concurrent_uploads: 2,
            acquire_timeout: Duration::from_secs(10),
            retry_after_secs: 1,
        }));
        let held = budget.acquire(900).await.expect("initial");
        let waiter_budget = Arc::clone(&budget);
        let handle = tokio::spawn(async move { waiter_budget.acquire(500).await });

        tokio::time::sleep(Duration::from_millis(40)).await;
        // Waiter acquired slot #2 and is blocked waiting on bytes.
        handle.abort();
        let _ = handle.await;

        assert_eq!(
            budget.available_slots(),
            1,
            "cancelled waiter released slot"
        );
        assert_eq!(budget.available_bytes(), 100);
        drop(held);
        assert_eq!(budget.available_slots(), 2);
        assert_eq!(budget.available_bytes(), 1000);
    }

    /// HSP-388 REV-03 AC#1: the reservation lives inside the worker for the
    /// worker's whole life. The awaiting future is detached (the way a
    /// cancelled request dies) while the worker is mid-flight on a
    /// deterministic barrier: the budget must still show the reservation
    /// held, and it must return only when the worker — and with it the
    /// lease and the bytes — is gone.
    #[tokio::test]
    async fn the_lease_lives_inside_the_worker_through_a_cancellation() {
        use std::sync::mpsc;

        let budget = Arc::new(UploadBudget::new(UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 4096,
            max_in_flight_bytes: 4096,
            max_concurrent_uploads: 1,
            acquire_timeout: Duration::from_secs(2),
            retry_after_secs: 1,
        }));
        let lease = budget.acquire(4096).await.expect("the whole budget");
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let task = tokio::spawn(super::with_lease_on_worker(
            lease,
            vec![7u8; 4096],
            move |buffer: &Vec<u8>| {
                started_tx.send(()).expect("the worker announces itself");
                // The deterministic barrier: the worker holds the buffer
                // (the bytes the reservation names) until the test opens.
                let _open = gate_rx.recv();
                buffer.len()
            },
        ));
        // The helper runs inside a spawned task: it must be polled for the
        // blocking worker to even start, so the wait yields instead of
        // blocking the executor.
        loop {
            match started_rx.try_recv() {
                Ok(()) => break,
                Err(mpsc::TryRecvError::Empty) => tokio::task::yield_now().await,
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!("the worker died before starting")
                }
            }
        }

        // The request is cancelled: its future detaches and dies. The lease
        // is not in it anymore, so the budget must stay held.
        drop(task);
        assert_eq!(
            budget.available_bytes(),
            0,
            "the reservation returned while the worker still holds the bytes"
        );

        // The worker finishes; the result — the lease with it — is dropped,
        // and only then the budget is whole again. The wait is a bounded
        // yield loop, not a sleep: the release is the synchronous tail of
        // the blocking task.
        drop(gate_tx);
        let mut yields = 0;
        while budget.available_bytes() != 4096 && yields < 10_000 {
            tokio::task::yield_now().await;
            yields += 1;
        }
        assert_eq!(budget.available_bytes(), 4096, "the budget is whole again");
    }

    /// HSP-388 REV-03 AC#2: the validation concurrency is the budget's own
    /// semaphore. One slot: a second validation saturates. N slots: N fit.
    #[tokio::test]
    async fn the_validation_concurrency_is_one_at_a_time_with_one_slot_and_n_with_n() {
        let one_at_a_time = UploadBudget::new(UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 4096,
            max_in_flight_bytes: 4096,
            max_concurrent_uploads: 1,
            acquire_timeout: Duration::ZERO,
            retry_after_secs: 3,
        });
        let first = one_at_a_time.acquire(4096).await.expect("the first fits");
        let second = one_at_a_time.acquire(4096).await;
        assert!(
            matches!(
                second,
                Err(UploadBudgetRefusal::Saturated {
                    retry_after_secs: 3
                })
            ),
            "with one slot, a second validation saturates"
        );
        drop(first);
        assert_eq!(one_at_a_time.available_slots(), 1);

        let four_at_once = UploadBudget::new(UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 4096,
            max_in_flight_bytes: 16 * 1024,
            max_concurrent_uploads: 4,
            acquire_timeout: Duration::ZERO,
            retry_after_secs: 3,
        });
        let leases: Vec<_> = futures_util::future::join_all((0..4).map(|_| {
            let budget = &four_at_once;
            async move { budget.acquire(4096).await }
        }))
        .await;
        assert!(
            leases.iter().all(|lease| lease.is_ok()),
            "with four slots, four validations fit"
        );
        assert_eq!(four_at_once.available_slots(), 0);
    }

    /// HSP-388 REV-03 AC#3: a mark is bound to the digest, the validator
    /// version and the expected identity. A tampered archive (other
    /// digest), a new validation policy (other validator version) or
    /// another identity is another key and never inherits it.
    #[test]
    fn a_validation_verdict_is_never_inherited_across_digest_validator_or_identity() {
        let budget = tight_budget(4096, 1);
        let key = crate::upload_budget::ValidationKey {
            digest: "aa".repeat(32),
            validator: "apm-verify-1".to_string(),
            identity: "acme/web-skills@1.0.0".to_string(),
        };
        assert!(!budget.the_validation_verdict(&key), "nothing recorded yet");
        budget.record_validation(key.clone());
        assert!(budget.the_validation_verdict(&key), "the mark answers");
        assert_eq!(budget.recorded_verdicts(), 1);

        let tampered = crate::upload_budget::ValidationKey {
            digest: "bb".repeat(32),
            validator: key.validator.clone(),
            identity: key.identity.clone(),
        };
        let policy_changed = crate::upload_budget::ValidationKey {
            digest: key.digest.clone(),
            validator: "apm-verify-2".to_string(),
            identity: key.identity.clone(),
        };
        let other_identity = crate::upload_budget::ValidationKey {
            digest: key.digest.clone(),
            validator: key.validator.clone(),
            identity: "acme/other-skills@1.0.0".to_string(),
        };
        for other in [&tampered, &policy_changed, &other_identity] {
            assert!(
                !budget.the_validation_verdict(other),
                "a mark is never inherited across {other:?}"
            );
        }
    }

    /// The verdict registry is bounded by construction: past the cap the
    /// oldest slice is evicted, so the budget never grows with the served
    /// set.
    #[test]
    fn the_verdict_registry_is_bounded() {
        let budget = tight_budget(4096, 1);
        for index in 0..(crate::upload_budget::MAX_VALIDATION_VERDICTS + 8) {
            budget.record_validation(crate::upload_budget::ValidationKey {
                digest: format!("{index:064x}"),
                validator: "apm-verify-1".to_string(),
                identity: "acme/web-skills@1.0.0".to_string(),
            });
        }
        assert!(
            budget.recorded_verdicts() <= crate::upload_budget::MAX_VALIDATION_VERDICTS,
            "the registry stays within its cap"
        );
    }

    fn the_indexed_key(index: usize) -> ValidationKey {
        crate::upload_budget::ValidationKey {
            digest: format!("{index:064x}"),
            validator: "apm-verify-1".to_string(),
            identity: "acme/web-skills@1.0.0".to_string(),
        }
    }

    /// HSP-395 AC#3: ten consumers joining the same key put **one**
    /// flight in the air — the first leads, the rest follow — and all of
    /// them collect the leader's settled verdict, which is recorded for
    /// the consumers that come later.
    #[tokio::test]
    async fn ten_consumers_of_the_same_key_put_one_flight_and_all_collect_the_verdict() {
        let budget = tight_budget(4096, 1);
        let key = the_indexed_key(1);
        let joins: Vec<_> = (0..10)
            .map(|_| budget.the_validation_flight(&key))
            .collect();
        assert!(
            matches!(joins[0], crate::upload_budget::ValidationJoin::Led(_)),
            "the first consumer leads the flight"
        );
        assert!(
            joins[1..]
                .iter()
                .all(|join| matches!(join, crate::upload_budget::ValidationJoin::Followed(_))),
            "every other consumer follows the live flight"
        );
        let mut followers = Vec::new();
        for join in joins {
            match join {
                crate::upload_budget::ValidationJoin::Followed(follower) => {
                    followers.push(follower)
                }
                crate::upload_budget::ValidationJoin::Led(leader) => leader.settle(true),
                crate::upload_budget::ValidationJoin::Recorded => {
                    panic!("nothing was recorded when the flight started")
                }
            }
        }
        for follower in followers {
            assert_eq!(
                follower.the_verdict().await,
                crate::upload_budget::ValidationOutcome::Validated,
                "the follower collects the leader's verdict"
            );
        }
        assert!(
            matches!(
                budget.the_validation_flight(&key),
                crate::upload_budget::ValidationJoin::Recorded
            ),
            "the settled flight answers later consumers from the verdict"
        );
        assert_eq!(budget.recorded_verdicts(), 1);
    }

    /// A different key is its own flight: following is bound to the key,
    /// never inherited across digest, validator or identity.
    #[test]
    fn another_key_leads_its_own_flight() {
        let budget = tight_budget(4096, 1);
        assert!(matches!(
            budget.the_validation_flight(&the_indexed_key(1)),
            crate::upload_budget::ValidationJoin::Led(_)
        ));
        assert!(matches!(
            budget.the_validation_flight(&the_indexed_key(2)),
            crate::upload_budget::ValidationJoin::Led(_)
        ));
    }

    /// A leader dropped without settling — its request was cancelled
    /// mid-validation — abandons the flight: its followers wake with the
    /// abandonment and the key can be led again by whoever comes next.
    #[tokio::test]
    async fn an_abandoned_leader_wakes_its_followers_and_frees_the_key() {
        let budget = tight_budget(4096, 1);
        let key = the_indexed_key(3);
        let leader = match budget.the_validation_flight(&key) {
            crate::upload_budget::ValidationJoin::Led(leader) => leader,
            _ => panic!("the first consumer leads"),
        };
        let follower = match budget.the_validation_flight(&key) {
            crate::upload_budget::ValidationJoin::Followed(follower) => follower,
            _ => panic!("the second consumer follows"),
        };
        // The cancellation: the leader's future dies without settling.
        drop(leader);
        assert_eq!(
            follower.the_verdict().await,
            crate::upload_budget::ValidationOutcome::Abandoned,
            "the follower wakes with the abandonment"
        );
        assert!(
            matches!(
                budget.the_validation_flight(&key),
                crate::upload_budget::ValidationJoin::Led(_)
            ),
            "the abandoned flight freed the key"
        );
    }

    /// A refused flight — the bytes failed the structural validation —
    /// settles every follower with the refusal: nobody re-validates the
    /// same bytes, and nothing is recorded for them.
    #[tokio::test]
    async fn a_rejected_flight_settles_its_followers_without_recording_a_verdict() {
        let budget = tight_budget(4096, 1);
        let key = the_indexed_key(4);
        let leader = match budget.the_validation_flight(&key) {
            crate::upload_budget::ValidationJoin::Led(leader) => leader,
            _ => panic!("the first consumer leads"),
        };
        let follower = match budget.the_validation_flight(&key) {
            crate::upload_budget::ValidationJoin::Followed(follower) => follower,
            _ => panic!("the second consumer follows"),
        };
        leader.settle(false);
        assert_eq!(
            follower.the_verdict().await,
            crate::upload_budget::ValidationOutcome::Rejected,
            "the follower collects the refusal"
        );
        assert_eq!(
            budget.recorded_verdicts(),
            0,
            "a refusal records no verdict"
        );
        assert!(
            matches!(
                budget.the_validation_flight(&key),
                crate::upload_budget::ValidationJoin::Led(_)
            ),
            "the refused flight freed the key for a retry"
        );
    }

    /// HSP-400 AC#3, the lifecycle the APM proxy handler now uses: the
    /// leader travels **into** the `spawn_blocking` worker and settles
    /// there, so the flight lives until the worker ends, not until the
    /// request that led it does.
    ///
    /// The barriers are deterministic channels, not sleeps: the worker
    /// announces itself and holds the buffer until the test opens. The
    /// request is cancelled mid-worker — its awaiting future detaches and
    /// dies the way a cancelled request does — and while the worker still
    /// runs, a new consumer finds the flight **live**: it follows, it
    /// never leads a second concurrent validation of the same key. When
    /// the worker settles, the followers collect the real verdict, the
    /// key answers later consumers from the recorded mark, and the lease
    /// died with the worker.
    #[tokio::test]
    async fn a_leader_cancelled_mid_worker_keeps_the_flight_alive_until_the_worker_settles() {
        use std::sync::mpsc;

        let budget = tight_budget(4096, 1);
        let key = the_indexed_key(5);
        let leader = match budget.the_validation_flight(&key) {
            crate::upload_budget::ValidationJoin::Led(leader) => leader,
            _ => panic!("the first consumer leads"),
        };
        let follower = match budget.the_validation_flight(&key) {
            crate::upload_budget::ValidationJoin::Followed(follower) => follower,
            _ => panic!("the second consumer follows"),
        };
        let lease = budget.acquire(1024).await.expect("the leader's lease");
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        // The exact handler pattern: the leader is moved into the worker
        // and settles there, after the CPU-bound work returns.
        let task = tokio::spawn(super::with_lease_on_worker(
            lease,
            vec![7u8; 64],
            move |buffer: &Vec<u8>| {
                started_tx.send(()).expect("the worker announces itself");
                // The deterministic barrier: the worker is alive and owns
                // the leader until the test releases it.
                let _open = gate_rx.recv();
                let verdict = !buffer.is_empty();
                leader.settle(verdict);
                verdict
            },
        ));
        loop {
            match started_rx.try_recv() {
                Ok(()) => break,
                Err(mpsc::TryRecvError::Empty) => tokio::task::yield_now().await,
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!("the worker died before starting")
                }
            }
        }

        // The request is cancelled mid-worker: the awaiting future
        // detaches and dies. The worker — and with it the leader — is not
        // in it anymore.
        drop(task);

        // While the worker runs, the flight is still live: a consumer
        // arriving now follows it, and can never open a second concurrent
        // validation of the same key.
        assert!(
            matches!(
                budget.the_validation_flight(&key),
                crate::upload_budget::ValidationJoin::Followed(_)
            ),
            "the cancelled request must not abandon a flight whose worker \
             still runs"
        );

        // The worker finishes and settles the real verdict, not an
        // abandonment.
        drop(gate_tx);
        assert_eq!(
            follower.the_verdict().await,
            crate::upload_budget::ValidationOutcome::Validated,
            "the follower collects the worker's verdict, never an \
             abandonment"
        );
        assert!(
            matches!(
                budget.the_validation_flight(&key),
                crate::upload_budget::ValidationJoin::Recorded
            ),
            "the settled verdict answers later consumers"
        );
        assert_eq!(budget.recorded_verdicts(), 1);
        let mut yields = 0;
        while budget.available_bytes() != 4096 && yields < 10_000 {
            tokio::task::yield_now().await;
            yields += 1;
        }
        assert_eq!(
            budget.available_bytes(),
            4096,
            "the lease died with the worker"
        );
    }

    /// HSP-395 AC#4: overflowing the registry evicts a bounded oldest
    /// slice — a burst of fresh verdicts never empties the registry
    /// wholesale, and a verdict recorded before the burst survives it.
    #[test]
    fn a_burst_of_fresh_verdicts_evicts_a_bounded_slice_not_the_registry() {
        let budget = tight_budget(4096, 1);
        for index in 0..crate::upload_budget::MAX_VALIDATION_VERDICTS {
            budget.record_validation(the_indexed_key(index));
        }
        // The burst: a quarter of the cap in fresh verdicts.
        for index in crate::upload_budget::MAX_VALIDATION_VERDICTS
            ..(crate::upload_budget::MAX_VALIDATION_VERDICTS
                + crate::upload_budget::MAX_VALIDATION_VERDICTS / 4)
        {
            budget.record_validation(the_indexed_key(index));
        }
        assert!(
            budget.recorded_verdicts() <= crate::upload_budget::MAX_VALIDATION_VERDICTS,
            "the registry stays within its cap through the burst"
        );
        assert!(
            budget.recorded_verdicts() > crate::upload_budget::MAX_VALIDATION_VERDICTS / 2,
            "the burst did not empty the registry: a bounded slice was evicted \
             (the wholesale emptying left a quarter of the cap or less)"
        );
        let survivor = the_indexed_key(crate::upload_budget::MAX_VALIDATION_VERDICTS / 2);
        assert!(
            budget.the_validation_verdict(&survivor),
            "a verdict recorded before the burst survives it"
        );
    }
}

/// The joint per-replica budget tests (HSP-403).
///
/// Estado ROJO deliberado: `BudgetClass`, `DataPlaneLimits`,
/// `DataPlaneRefusal`, `BudgetLease` y los métodos de clase
/// (`the_joint_budget`, `acquire_validation`, `acquire_maintenance`,
/// `acquire_download`, `acquire_multipart_bytes`, `try_multipart_session`,
/// `acquire_spool`, `the_deployment_ceiling`) todavia no existen
/// (E0432/E0599); este modulo fija el contrato verificable del presupuesto
/// CONJUNTO, no la entrega. La implementacion llega en el siguiente commit.
#[cfg(test)]
mod hsp403_joint_budget_tests {
    use super::*;

    /// Small deterministic joint limits: tiny class counters, zero wait
    /// (instant fail-closed), a finite `Retry-After`.
    fn the_joint_limits() -> DataPlaneLimits {
        DataPlaneLimits {
            max_concurrent_validations: 1,
            max_multipart_sessions: 1,
            max_multipart_bytes: 1024,
            max_maintenance_transfers: 1,
            max_maintenance_bytes: 512,
            max_concurrent_per_account: 2,
            max_spool_bytes: 4096,
            replicas: 3,
        }
    }

    fn the_joint_budget(pool: usize, upload_slots: usize, joint: DataPlaneLimits) -> UploadBudget {
        UploadBudget::the_joint_budget(
            UploadBudgetLimits {
                max_metadata_bytes: 1024,
                max_payload_bytes: 4096,
                max_in_flight_bytes: pool,
                max_concurrent_uploads: upload_slots,
                acquire_timeout: Duration::ZERO,
                retry_after_secs: 2,
            },
            joint,
        )
    }

    /// The maintenance class holds a SHARE of the pool, never the whole:
    /// while a sweep holds its entire cap, a publish is still admitted.
    /// Today there is no maintenance class at all, so any bulk transfer
    /// can starve every interactive request (ROJO: mantenimiento que
    /// monopoliza el trafico).
    #[tokio::test]
    async fn maintenance_holding_its_whole_share_leaves_interactive_room() {
        let budget = the_joint_budget(2048, 2, the_joint_limits());
        let sweep = budget
            .acquire_maintenance(512)
            .await
            .expect("the sweep fits its own share");
        assert_eq!(sweep.reserved_bytes(), 512);
        // A single need above the class cap is refused finite and typed,
        // before any byte is assigned.
        let err = budget
            .acquire_maintenance(1024)
            .await
            .expect_err("above the maintenance share nothing fits");
        assert_eq!(
            err,
            DataPlaneRefusal::ExceedsBudget {
                class: BudgetClass::Maintenance
            },
            "the refusal names the class and is finite"
        );
        assert_eq!(budget.available_bytes(), 2048, "nothing was assigned");

        // Interactive traffic keeps its room while the sweep runs.
        let publish = budget.acquire(1024).await.expect("publish keeps its room");
        assert_eq!(budget.available_bytes(), 2048 - 512 - 1024);
        drop(sweep);
        drop(publish);
        assert_eq!(budget.available_bytes(), 2048);
    }

    /// The validation CPU has its own turns: an upload holding every
    /// upload slot does not block a validation that has CPU turns free
    /// and pool room. Today the validation rides the upload turnstile,
    /// so the same scenario is refused with the upload's saturation
    /// (ROJO: la CPU de validacion acoplada al turno de subida).
    #[tokio::test]
    async fn the_validation_cpu_has_its_own_turns_not_the_upload_turnstile() {
        let budget = the_joint_budget(2048, 1, the_joint_limits());
        let publish = budget.acquire(1024).await.expect("the only upload turn");
        assert_eq!(budget.available_slots(), 0, "the upload turnstile is spent");

        let validation = budget
            .acquire_validation(1024)
            .await
            .expect("validation has its own CPU turns");
        assert_eq!(budget.available_bytes(), 0, "the joint pool is the sum");

        // A second validation waits for the CPU turn, not for an upload
        // slot: with zero timeout the saturation is the validation class.
        let err = budget
            .acquire_validation(1)
            .await
            .expect_err("one CPU turn is taken");
        assert_eq!(
            err,
            DataPlaneRefusal::ClassSaturated {
                class: BudgetClass::Validation,
                retry_after_secs: 2
            }
        );
        drop(publish);
        drop(validation);
        assert_eq!(budget.available_bytes(), 2048);
        assert_eq!(budget.available_slots(), 1);
    }

    /// AC#1: uploads, downloads and validations TOGETHER above the limit
    /// answer a typed, finite refusal BEFORE assigning bytes: the pool
    /// counters do not move, and the refusal says which capacity ran out
    /// and when to come back.
    #[tokio::test]
    async fn a_combined_burst_is_refused_typed_and_finite_before_bytes() {
        let budget = the_joint_budget(2048, 4, the_joint_limits());
        let publish = budget.acquire(1024).await.expect("publish");
        let validation = budget
            .acquire_validation(1024)
            .await
            .expect("validation");
        assert_eq!(budget.available_bytes(), 0);

        // The download draws the same joint pool: saturated, finitely.
        let err = budget
            .acquire_download(512, Some("acme"))
            .await
            .expect_err("the joint pool is spent");
        assert_eq!(
            err,
            DataPlaneRefusal::PoolSaturated { retry_after_secs: 2 }
        );
        assert_eq!(budget.available_bytes(), 0, "no byte was assigned");

        drop(publish);
        let admitted = budget
            .acquire_download(512, Some("acme"))
            .await
            .expect("admitted once the pool has room");
        assert_eq!(admitted.reserved_bytes(), 512);
        drop(admitted);
        drop(validation);
        assert_eq!(budget.available_bytes(), 2048);
    }

    /// AC#1: cancellation leaks nothing and releases nothing early: a
    /// download waiter cancelled mid-wait leaves the pool whole, and a
    /// lease that already held permits keeps them until IT dies.
    #[tokio::test]
    async fn cancellation_leaks_no_permit_and_releases_nothing_early() {
        let budget = Arc::new(the_joint_budget(1024, 2, the_joint_limits()));
        let held = budget.acquire_download(768, Some("acme")).await.expect("held");
        let waiter_budget = Arc::clone(&budget);
        let waiter =
            tokio::spawn(async move { waiter_budget.acquire_download(768, Some("acme")).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        waiter.abort();
        let _ = waiter.await;
        assert_eq!(
            budget.available_bytes(),
            1024 - 768,
            "the cancelled waiter leaked nothing"
        );
        // The survivor keeps its reservation until it dies: nothing is
        // released prematurely.
        assert_eq!(held.reserved_bytes(), 768);
        assert_eq!(budget.available_bytes(), 256);
        drop(held);
        assert_eq!(budget.available_bytes(), 1024);
    }

    /// AC#3: the per-account fairness saturates the SAME WAY for every
    /// account, it never says whether a blob exists, and it is not an
    /// IAM bypass: the refusal is the budget's, the authorization stays
    /// per request.
    #[tokio::test]
    async fn per_account_fairness_saturates_indistinctly_without_telling_blobs() {
        let budget = the_joint_budget(4096, 8, the_joint_limits());
        let first = budget
            .acquire_download(16, Some("acme"))
            .await
            .expect("first of acme");
        let second = budget
            .acquire_download(16, Some("acme"))
            .await
            .expect("second of acme");
        let err = budget
            .acquire_download(16, Some("acme"))
            .await
            .expect_err("acme spent its share");
        assert_eq!(
            err,
            DataPlaneRefusal::AccountSaturated { retry_after_secs: 2 }
        );
        // Another account is not punished for acme's share.
        let other = budget
            .acquire_download(16, Some("galematiques"))
            .await
            .expect("another account keeps its own share");
        // The refusal is a capacity answer, not an existence oracle.
        let said = err.to_string();
        assert!(
            !said.contains("blob") && !said.contains("digest") && !said.contains("asset"),
            "the fairness refusal never speaks about content: {said}"
        );
        drop(first);
        let again = budget
            .acquire_download(16, Some("acme"))
            .await
            .expect("released share is reusable");
        drop(second);
        drop(other);
        drop(again);
    }

    /// AC#2: the staging disk (spool) is its own budget, not the RAM
    /// pool: filling the spool leaves the memory pool whole, and an
    /// oversized spool need is refused finite before anything is staged.
    #[tokio::test]
    async fn the_spool_gate_is_disk_and_not_the_ram_pool() {
        let budget = the_joint_budget(2048, 2, the_joint_limits());
        let staged = budget.acquire_spool(4096).await.expect("the whole spool");
        assert_eq!(budget.available_bytes(), 2048, "spool is not RAM");
        let err = budget
            .acquire_spool(1)
            .await
            .expect_err("the spool is full");
        assert_eq!(
            err,
            DataPlaneRefusal::SpoolSaturated { retry_after_secs: 2 }
        );
        // RAM traffic does not care about a full disk gate.
        let publish = budget.acquire(512).await.expect("RAM keeps its own pool");
        drop(staged);
        drop(publish);
    }

    /// An oversized staging need is refused as `SpoolExceeds` before any
    /// byte: retrying cannot fit a single write past the ceiling.
    #[tokio::test]
    async fn an_oversized_spool_need_is_refused_before_bytes() {
        let budget = the_joint_budget(4096, 2, the_joint_limits());
        let err = budget
            .acquire_spool(8192)
            .await
            .expect_err("past the spool ceiling nothing fits");
        assert_eq!(err, DataPlaneRefusal::SpoolExceeds);
    }

    /// The multipart class: the parts pending and the one being built
    /// draw the class cap; the session slot is one per live staging
    /// stream; everything returns on drop.
    #[tokio::test]
    async fn multipart_parts_pending_and_the_one_being_built_draw_the_class() {
        let budget = the_joint_budget(4096, 2, the_joint_limits());
        let session = budget.try_multipart_session().expect("one session slot");
        let err = budget
            .try_multipart_session()
            .expect_err("one live staging stream at a time");
        assert_eq!(
            err,
            DataPlaneRefusal::ClassSaturated {
                class: BudgetClass::Multipart,
                retry_after_secs: 2
            }
        );
        let building = budget
            .acquire_multipart_bytes(512)
            .await
            .expect("the part being built");
        let flying = budget
            .acquire_multipart_bytes(512)
            .await
            .expect("the part pending in flight");
        let err = budget
            .acquire_multipart_bytes(1)
            .await
            .expect_err("the class cap is 1024");
        assert_eq!(
            err,
            DataPlaneRefusal::ClassSaturated {
                class: BudgetClass::Multipart,
                retry_after_secs: 2
            }
        );
        drop(building);
        drop(flying);
        drop(session);
        let retry = budget
            .acquire_multipart_bytes(512)
            .await
            .expect("everything returned");
        drop(retry);
    }

    /// The deployment ceiling is per replica TIMES replicas, EXPOSED for
    /// operators, and never deduced from the local semaphore: the budget
    /// keeps enforcing the per-replica pool.
    #[test]
    fn the_deployment_ceiling_is_exposed_and_never_a_semaphore() {
        let joint = the_joint_limits();
        let budget = the_joint_budget(2048, 2, joint);
        let ceiling = budget
            .the_deployment_ceiling()
            .expect("a joint budget exposes the deployment ceiling");
        assert_eq!(ceiling.per_replica_bytes, 2048);
        assert_eq!(ceiling.replicas, 3);
        assert_eq!(ceiling.total_bytes(), 6144);
        // The enforcement stays local: the pool is 2048, not 6144.
        assert_eq!(budget.max_in_flight_bytes(), 2048);
        // A standalone budget does not pretend to know the deployment.
        let standalone = UploadBudget::for_body_limit(1024);
        assert!(standalone.the_deployment_ceiling().is_none());
    }

    /// The joint budget keeps every living contract of HSP-388/395/400:
    /// the upload admission, the flight registry and the worker pattern
    /// answer the same over the joint pool.
    #[tokio::test]
    async fn the_joint_budget_keeps_the_upload_contracts() {
        let budget = the_joint_budget(1024, 1, the_joint_limits());
        let lease = budget.acquire(1024).await.expect("the whole pool");
        let err = budget.acquire(1).await.expect_err("saturated");
        assert_eq!(
            err,
            UploadBudgetRefusal::Saturated { retry_after_secs: 2 }
        );
        drop(lease);
        assert_eq!(budget.available_bytes(), 1024);
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use axum::Router;
    use chrono::Utc;
    use hodei_authz::{
        AccountId, AuthenticationError, AuthorizationOutcome, AuthorizationRequest, Credentials,
        PrincipalAuthenticator, PrincipalClaims, PrincipalId,
    };
    use hodei_catalog::{
        AssetDeletion, AssetDisposition, AssetRecord, BlobReference, CatalogError, CatalogReader,
        CatalogWriter, DigestScope, MutableTag, PackageCoordinates, PackageVersion, Precondition,
        Publication, PublishOutcome, ReferrerRecord, RepositoryConfig, RepositoryDescriptor,
        RepositoryFormat, RepositoryMode, TrustState,
    };
    use hodei_evidence::ContentDigest;
    use hodei_hub::blob::FileBlobStore;
    use hodei_policies::build_schema::error::BuildSchemaError;
    use hodei_policies::build_schema::ports::SchemaStoragePort;
    use kernel::Hrn;
    use tempfile::TempDir;

    use crate::app_state::AppState;
    use crate::authorization::AuthorizerPort;
    use crate::composition_root::CompositionRoot;
    use crate::config::AppConfig;
    use crate::quota::QuotaLimits;
    use crate::router::build_router;
    use crate::upload_budget::{UploadBudget, UploadBudgetLimits};

    #[derive(Clone)]
    struct StubSchemaStorage;

    #[async_trait]
    impl SchemaStoragePort for StubSchemaStorage {
        async fn save_schema(
            &self,
            _schema_json: String,
            _version: Option<String>,
        ) -> Result<String, BuildSchemaError> {
            Ok("stub".to_string())
        }

        async fn get_latest_schema(&self) -> Result<Option<String>, BuildSchemaError> {
            Ok(None)
        }

        async fn get_schema_by_version(
            &self,
            _version: &str,
        ) -> Result<Option<String>, BuildSchemaError> {
            Ok(None)
        }

        async fn delete_schema(&self, _schema_id: &str) -> Result<bool, BuildSchemaError> {
            Ok(false)
        }

        async fn list_schema_versions(&self) -> Result<Vec<String>, BuildSchemaError> {
            Ok(vec![])
        }
    }

    struct StubPolicyAdapter;

    #[async_trait]
    impl hodei_iam::features::create_policy::ports::CreatePolicyPort for StubPolicyAdapter {
        async fn create(
            &self,
            _command: hodei_iam::features::create_policy::dto::CreatePolicyCommand,
        ) -> Result<
            hodei_iam::features::create_policy::dto::CreatedPolicy,
            hodei_iam::features::create_policy::error::CreatePolicyError,
        > {
            Err(
                hodei_iam::features::create_policy::error::CreatePolicyError::StorageError(
                    "stub".into(),
                ),
            )
        }
    }

    #[async_trait]
    impl hodei_iam::features::get_policy::ports::PolicyReader for StubPolicyAdapter {
        async fn get_by_hrn(
            &self,
            _hrn: &Hrn,
        ) -> Result<
            hodei_iam::features::get_policy::dto::PolicyView,
            hodei_iam::features::get_policy::error::GetPolicyError,
        > {
            Err(
                hodei_iam::features::get_policy::error::GetPolicyError::PolicyNotFound(
                    "stub".into(),
                ),
            )
        }
    }

    #[async_trait]
    impl hodei_iam::features::list_policies::ports::PolicyLister for StubPolicyAdapter {
        async fn list(
            &self,
            _query: hodei_iam::features::list_policies::dto::ListPoliciesQuery,
        ) -> Result<
            hodei_iam::features::list_policies::dto::ListPoliciesResponse,
            hodei_iam::features::list_policies::error::ListPoliciesError,
        > {
            Ok(
                hodei_iam::features::list_policies::dto::ListPoliciesResponse {
                    policies: vec![],
                    total_count: 0,
                    has_next_page: false,
                    has_previous_page: false,
                },
            )
        }
    }

    #[async_trait]
    impl hodei_iam::features::update_policy::ports::UpdatePolicyPort for StubPolicyAdapter {
        async fn update(
            &self,
            _command: hodei_iam::features::update_policy::dto::UpdatePolicyCommand,
        ) -> Result<
            hodei_iam::features::update_policy::dto::PolicyView,
            hodei_iam::features::update_policy::error::UpdatePolicyError,
        > {
            Err(
                hodei_iam::features::update_policy::error::UpdatePolicyError::PolicyNotFound(
                    "stub".into(),
                ),
            )
        }
    }

    #[async_trait]
    impl hodei_iam::features::delete_policy::ports::DeletePolicyPort for StubPolicyAdapter {
        async fn delete(
            &self,
            _policy_id: &str,
        ) -> Result<(), hodei_iam::features::delete_policy::error::DeletePolicyError> {
            Ok(())
        }
    }

    #[async_trait]
    impl hodei_iam::features::evaluate_iam_policies::ports::PolicyFinderPort for StubPolicyAdapter {
        async fn get_effective_policies(
            &self,
            _principal_hrn: &Hrn,
        ) -> Result<
            kernel::domain::policy::HodeiPolicySet,
            hodei_iam::features::evaluate_iam_policies::ports::PolicyFinderError,
        > {
            Ok(kernel::domain::policy::HodeiPolicySet::new(Vec::new()))
        }
    }

    struct PermitAllAuthorizer;
    impl AuthorizerPort for PermitAllAuthorizer {
        fn authorize(&self, _request: &AuthorizationRequest) -> AuthorizationOutcome {
            AuthorizationOutcome::Permit
        }
    }

    struct StaticAuthenticator;
    #[async_trait]
    impl PrincipalAuthenticator for StaticAuthenticator {
        async fn authenticate(
            &self,
            _credentials: &Credentials,
        ) -> Result<PrincipalClaims, AuthenticationError> {
            Ok(PrincipalClaims::new(
                PrincipalId::new("hrn:hodei:iam::acme:User/alice").unwrap(),
                AccountId::new("acme").unwrap(),
            ))
        }
    }

    #[derive(Default)]
    struct CatalogState {
        repos: HashMap<(String, String), RepositoryDescriptor>,
        assets: HashMap<(String, String, String), AssetRecord>,
    }

    #[derive(Default)]
    pub(crate) struct InMemoryCatalog {
        state: Mutex<CatalogState>,
    }

    impl InMemoryCatalog {
        pub(crate) fn add_repository(
            &self,
            account: &str,
            repo_key: &str,
            format: RepositoryFormat,
            settings: serde_json::Value,
        ) {
            let now = Utc::now();
            let descriptor = RepositoryDescriptor {
                repo_key: repo_key.to_string(),
                account: account.to_string(),
                hrn: Hrn::from_string(&format!(
                    "hrn:hodei:artifacts:eu:{account}:repository/{repo_key}"
                ))
                .expect("valid hrn"),
                format,
                mode: RepositoryMode::Hosted,
                config: RepositoryConfig {
                    version: 1,
                    digest_scope: DigestScope::Global,
                    config_settings: settings,
                },
                created_at: now,
                updated_at: now,
            };
            self.state
                .lock()
                .unwrap()
                .repos
                .insert((account.to_string(), repo_key.to_string()), descriptor);
        }

        pub(crate) fn asset_count(&self) -> usize {
            self.state.lock().unwrap().assets.len()
        }
    }

    #[async_trait]
    impl CatalogReader for InMemoryCatalog {
        async fn repository(
            &self,
            principal_account: &str,
            repo_key: &str,
        ) -> Result<RepositoryDescriptor, CatalogError> {
            self.state
                .lock()
                .unwrap()
                .repos
                .get(&(principal_account.to_string(), repo_key.to_string()))
                .cloned()
                .ok_or_else(|| CatalogError::Missing {
                    kind: "repository",
                    key: repo_key.to_string(),
                })
        }

        async fn assets_under(
            &self,
            principal_account: &str,
            repository: &str,
            prefix: &str,
        ) -> Result<Vec<AssetRecord>, CatalogError> {
            let mut found: Vec<AssetRecord> = self
                .state
                .lock()
                .unwrap()
                .assets
                .values()
                .filter(|asset| {
                    asset.account == principal_account
                        && asset.repository == repository
                        && asset.asset_path.starts_with(prefix)
                })
                .cloned()
                .collect();
            found.sort_by(|a, b| a.asset_path.cmp(&b.asset_path));
            Ok(found)
        }

        async fn asset(
            &self,
            principal_account: &str,
            repository: &str,
            asset_path: &str,
        ) -> Result<AssetRecord, CatalogError> {
            self.state
                .lock()
                .unwrap()
                .assets
                .get(&(
                    principal_account.to_string(),
                    repository.to_string(),
                    asset_path.to_string(),
                ))
                .cloned()
                .ok_or_else(|| CatalogError::Missing {
                    kind: "asset",
                    key: asset_path.to_string(),
                })
        }

        async fn version(
            &self,
            _principal_account: &str,
            _repository: &str,
            coordinates: &PackageCoordinates,
        ) -> Result<PackageVersion, CatalogError> {
            Err(CatalogError::Missing {
                kind: "version",
                key: coordinates.package_name.clone(),
            })
        }

        async fn tag(
            &self,
            _principal_account: &str,
            _repository: &str,
            tag_name: &str,
        ) -> Result<MutableTag, CatalogError> {
            Err(CatalogError::Missing {
                kind: "tag",
                key: tag_name.to_string(),
            })
        }

        async fn reference(
            &self,
            _principal_account: &str,
            _repository: &str,
            asset_path: &str,
        ) -> Result<BlobReference, CatalogError> {
            Err(CatalogError::Missing {
                kind: "reference",
                key: asset_path.to_string(),
            })
        }

        async fn tags(
            &self,
            _principal_account: &str,
            _repository: &str,
        ) -> Result<Vec<MutableTag>, CatalogError> {
            Ok(vec![])
        }

        async fn referrers(
            &self,
            _principal_account: &str,
            _repository: &str,
            _subject: &ContentDigest,
        ) -> Result<Vec<ReferrerRecord>, CatalogError> {
            Ok(vec![])
        }
    }

    #[async_trait]
    impl CatalogWriter for InMemoryCatalog {
        async fn create_repository(
            &self,
            principal_account: &str,
            descriptor: RepositoryDescriptor,
        ) -> Result<RepositoryDescriptor, CatalogError> {
            self.state.lock().unwrap().repos.insert(
                (principal_account.to_string(), descriptor.repo_key.clone()),
                descriptor.clone(),
            );
            Ok(descriptor)
        }

        async fn update_config(
            &self,
            principal_account: &str,
            repo_key: &str,
            config: RepositoryConfig,
        ) -> Result<RepositoryDescriptor, CatalogError> {
            let mut guard = self.state.lock().unwrap();
            let repo = guard
                .repos
                .get_mut(&(principal_account.to_string(), repo_key.to_string()))
                .ok_or_else(|| CatalogError::Missing {
                    kind: "repository",
                    key: repo_key.to_string(),
                })?;
            repo.config = config;
            Ok(repo.clone())
        }

        async fn publish(
            &self,
            principal_account: &str,
            publication: Publication,
        ) -> Result<PublishOutcome, CatalogError> {
            let mut guard = self.state.lock().unwrap();
            let key = (
                principal_account.to_string(),
                publication.repository.clone(),
                publication.asset_path.clone(),
            );
            let existing = guard.assets.get(&key);
            if let Some(precondition) = &publication.precondition {
                match precondition {
                    Precondition::Absent if existing.is_some() => {
                        return Err(CatalogError::PreconditionFailed {
                            kind: "asset",
                            key: publication.asset_path.clone(),
                            detail: "asset already exists".into(),
                        });
                    }
                    Precondition::Present(expected) => match existing {
                        Some(current) if expected.contains(&current.digest) => {}
                        _ => {
                            return Err(CatalogError::PreconditionFailed {
                                kind: "asset",
                                key: publication.asset_path.clone(),
                                detail: "digest mismatch".into(),
                            });
                        }
                    },
                    _ => {}
                }
            }
            if !publication.overwrite && existing.is_some() {
                return Err(CatalogError::Conflict {
                    kind: "asset",
                    key: publication.asset_path.clone(),
                    detail: "asset already exists".into(),
                });
            }
            let now = Utc::now();
            let version = PackageVersion {
                account: principal_account.to_string(),
                repository: publication.repository.clone(),
                coordinates: publication.coordinates.clone(),
                digest: publication.digest.clone(),
                size_bytes: publication.size_bytes,
                published_at: now,
            };
            let asset = AssetRecord {
                account: principal_account.to_string(),
                repository: publication.repository.clone(),
                asset_path: publication.asset_path.clone(),
                coordinates: publication.coordinates.clone(),
                digest: publication.digest.clone(),
                size_bytes: publication.size_bytes,
                subject: publication.subject.clone(),
                updated_at: now,
            };
            let reference = BlobReference {
                account: principal_account.to_string(),
                repository: publication.repository.clone(),
                asset_path: publication.asset_path.clone(),
                digest: publication.digest.clone(),
                scope: DigestScope::Global,
                size_bytes: publication.size_bytes,
                trust_state: TrustState::Quarantined,
                updated_at: now,
            };
            let created = existing.is_none();
            guard.assets.insert(key, asset.clone());
            Ok(PublishOutcome {
                version,
                asset,
                reference,
                created,
                disposition: if created {
                    AssetDisposition::Created
                } else {
                    AssetDisposition::Replaced
                },
            })
        }

        async fn move_tag(
            &self,
            _principal_account: &str,
            _repository: &str,
            tag_name: &str,
            _coordinates: PackageCoordinates,
        ) -> Result<MutableTag, CatalogError> {
            Err(CatalogError::Missing {
                kind: "tag",
                key: tag_name.to_string(),
            })
        }

        async fn move_asset(
            &self,
            _principal_account: &str,
            _repository: &str,
            asset_path: &str,
            _coordinates: PackageCoordinates,
        ) -> Result<AssetRecord, CatalogError> {
            Err(CatalogError::Missing {
                kind: "asset",
                key: asset_path.to_string(),
            })
        }

        async fn delete_asset(
            &self,
            _principal_account: &str,
            _repository: &str,
            _asset_path: &str,
            _actor: &str,
            _correlation_id: &str,
        ) -> Result<AssetDeletion, CatalogError> {
            Ok(AssetDeletion {
                removed: false,
                released: vec![],
                versions_removed: 0,
                settled: true,
                partial: false,
            })
        }
    }

    pub(crate) struct UploadTestHarness {
        pub(crate) router: Router,
        pub(crate) state: AppState,
        pub(crate) catalog: Arc<InMemoryCatalog>,
        pub(crate) store: Arc<FileBlobStore>,
        pub(crate) _dir: TempDir,
    }

    impl UploadTestHarness {
        pub(crate) fn new(
            format: RepositoryFormat,
            repo_key: &str,
            repo_settings: serde_json::Value,
            budget_limits: UploadBudgetLimits,
            quota_limits: QuotaLimits,
        ) -> Self {
            Self::new_wired(
                format,
                repo_key,
                repo_settings,
                budget_limits,
                quota_limits,
                |state| state,
            )
        }

        /// The harness with an extra wiring step applied to the state before
        /// the router is built. It lets a suite mount what the production
        /// composition roots mount and the plain harness does not carry
        /// (a proxy plane, a decorated content store), keeping every other
        /// stub identical.
        pub(crate) fn new_wired(
            format: RepositoryFormat,
            repo_key: &str,
            repo_settings: serde_json::Value,
            budget_limits: UploadBudgetLimits,
            quota_limits: QuotaLimits,
            wiring: impl FnOnce(AppState) -> AppState,
        ) -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let store = Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("cas store"));
            let catalog = Arc::new(InMemoryCatalog::default());
            catalog.add_repository("acme", repo_key, format, repo_settings);

            let root = CompositionRoot::production(
                Arc::new(StubSchemaStorage),
                Arc::new(StubPolicyAdapter),
            );
            let max_body = budget_limits.max_payload_bytes;
            let state = AppState::from_composition_root("test".to_string(), root)
                .with_authorization(Arc::new(PermitAllAuthorizer))
                .with_authenticator(Arc::new(StaticAuthenticator))
                .with_catalog(catalog.clone(), catalog.clone())
                .with_content_store(store.clone())
                .with_body_limit(max_body)
                .with_upload_budget(UploadBudget::new(budget_limits))
                .with_quota(quota_limits);
            let state = wiring(state);

            let mut config = AppConfig::default();
            config.security.raw_api_enabled = true;
            config.server.max_body_size = max_body;
            config.server.request_timeout_secs = 30;
            let router = build_router(state.clone(), &config);

            Self {
                router,
                state,
                catalog,
                store,
                _dir: dir,
            }
        }
    }
}
