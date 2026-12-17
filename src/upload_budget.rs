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

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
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

/// Default staging disk (spool) ceiling: 2 GiB per replica. The verified
/// read above 1 MiB stages privately on this disk,
/// so an undeclared budget used to be an unlimited one; the resolved
/// default is this finite ceiling, aligned with the ephemeral storage the
/// deployments give the spool (the chart's `verifiedSpool` `emptyDir`).
pub const DEFAULT_MAX_SPOOL_BYTES: usize = 2 * 1024 * 1024 * 1024;

/// The unit one spool permit names, in bytes: 1 MiB.
///
/// The spool semaphore counts in these chunks, NOT in raw bytes: a permit
/// count must fit the semaphore's `u32` range, and a byte-counted ceiling
/// above 4 GiB would make every larger single admission die in the
/// conversion (`u32::try_from`) before the ceiling itself had a word — a
/// supported size refused by permit arithmetic. With 1 MiB chunks any
/// ceiling the configuration accepts (up to
/// `u32::MAX * THE_SPOOL_PERMIT_BYTES`) admits any need it holds. A need
/// under one chunk rounds up to one: the over-reservation is bounded by
/// the chunk and the admission check stays in bytes.
pub const THE_SPOOL_PERMIT_BYTES: usize = 1024 * 1024;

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

/// The classes of the joint per-replica data plane (HSP-403).
///
/// The memory is ONE joint pool: every class draws the same replica's RAM
/// semaphore, so uploads, downloads, validations and maintenance together
/// can never exceed the limit the deployment declared. What the classes
/// bound on top is WHO may take how much of that pool, so no single class
/// starves the traffic of another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BudgetClass {
    /// npm/PyPI publishes: the wire buffers and the decoded payloads.
    Upload,
    /// Streaming downloads: the chunk in flight and the frames delivered.
    Download,
    /// Structural validation: the CPU turns of the workers and their buffers.
    Validation,
    /// Multipart writes: the parts pending and the one being built.
    Multipart,
    /// Maintenance transfers: collection sweeps, verification, repairs.
    Maintenance,
}

impl BudgetClass {
    /// The name the refusals and the boot report use.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Upload => "upload",
            Self::Download => "download",
            Self::Validation => "validation",
            Self::Multipart => "multipart",
            Self::Maintenance => "maintenance",
        }
    }
}

/// The named bundle of joint limits the configuration resolves (HSP-403 AC#4).
///
/// The three profiles are coherent bundles over a pool: `lean` keeps the
/// classes tight so a small replica serves traffic without thrashing,
/// `throughput` opens them so a big replica does not strangle its own
/// maintenance. The absent profile is `balanced`: a deployment that says
/// nothing gets what it had plus the joint classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BudgetProfile {
    /// Tight classes over a small pool.
    Lean,
    /// The coherent middle; the default.
    #[default]
    Balanced,
    /// Wide classes over a large pool.
    Throughput,
}

impl BudgetProfile {
    /// The declared names, in the order the refusal lists them.
    pub const THE_NAMES: [&'static str; 3] = ["lean", "balanced", "throughput"];

    /// The profile of a declared name, `None` outside the declaration.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "lean" => Some(Self::Lean),
            "balanced" => Some(Self::Balanced),
            "throughput" => Some(Self::Throughput),
            _ => None,
        }
    }

    /// The declared name of this profile.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Lean => "lean",
            Self::Balanced => "balanced",
            Self::Throughput => "throughput",
        }
    }

    /// The minimum pool, in bytes, this profile stays coherent over: below
    /// it the class shares would be nonsense (`0`-ish) or would starve one
    /// class to nothing. Explicit configuration below the minimum fails.
    pub fn the_minimum_pool(&self) -> usize {
        match self {
            Self::Lean => 1024 * 1024,
            Self::Balanced => 4 * 1024 * 1024,
            Self::Throughput => 16 * 1024 * 1024,
        }
    }

    /// The class defaults the profile resolves over `pool`:
    /// `(validations, sessions, multipart_bytes, transfers, maintenance_bytes)`.
    pub fn the_class_defaults(&self, pool: usize) -> (usize, usize, usize, usize, usize) {
        match self {
            Self::Lean => (2, 2, pool / 2, 1, (pool / 8).max(64 * 1024)),
            Self::Balanced => (4, 4, pool / 2, 1, (pool / 4).max(256 * 1024)),
            Self::Throughput => (8, 8, pool / 2, 2, (pool / 2).max(1024 * 1024)),
        }
    }
}

/// The joint per-replica limits, resolved from the configuration (HSP-403).
///
/// `0` in `max_concurrent_per_account` is **not** a broken ceiling but the
/// DECLARED unlimited: that scope says what the budget does not bound, and
/// the declaration is the honest answer. `max_spool_bytes` is finite by
/// default ([`DEFAULT_MAX_SPOOL_BYTES`]): the spool is a
/// real disk an operator must be able to size, and only an EXPLICIT `0`
/// declares it unlimited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPlaneLimits {
    /// The profile the resolution came from.
    pub profile: BudgetProfile,
    /// Concurrent validation workers (the validation CPU turns).
    pub max_concurrent_validations: usize,
    /// Concurrent live staging streams (multipart sessions).
    pub max_multipart_sessions: usize,
    /// Bytes the multipart class holds at once: the parts pending and the
    /// one being built, across every live session.
    pub max_multipart_bytes: usize,
    /// Concurrent maintenance transfers.
    pub max_maintenance_transfers: usize,
    /// Bytes maintenance holds at once: a SHARE of the pool, never the whole.
    pub max_maintenance_bytes: usize,
    /// Live leases per account; `0` is the declared unlimited.
    pub max_concurrent_per_account: usize,
    /// Staging disk ceiling in bytes, finite by default
    /// ([`DEFAULT_MAX_SPOOL_BYTES`]); an explicit `0` is the declared
    /// unlimited.
    pub max_spool_bytes: usize,
    /// How many replicas the deployment runs: the ceiling of the deployment
    /// is per replica TIMES replicas, EXPOSED and never a semaphore.
    pub replicas: u32,
    /// The pool this resolution was computed against, per replica.
    pub per_replica_bytes: usize,
}

impl DataPlaneLimits {
    /// The declared name of the profile this resolution came from.
    pub fn profile_name(&self) -> &'static str {
        self.profile.as_str()
    }

    /// The deployment ceiling: per replica TIMES replicas. Exposed for
    /// operators and observability; the enforcement stays local per
    /// replica, because a semaphore of one process does not know about the
    /// replicas it does not live in.
    pub fn the_deployment_ceiling(&self) -> usize {
        self.per_replica_bytes
            .saturating_mul(self.replicas.max(1) as usize)
    }
}

/// The deployment ceiling a joint budget exposes (HSP-403).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeploymentCeiling {
    /// The per-replica pool the replica enforces.
    pub per_replica_bytes: usize,
    /// The replicas the deployment declares.
    pub replicas: u32,
}

impl DeploymentCeiling {
    /// The whole deployment's in-flight ceiling: per replica TIMES replicas.
    pub fn total_bytes(&self) -> usize {
        self.per_replica_bytes
            .saturating_mul(self.replicas.max(1) as usize)
    }
}

/// The RAM the budget does NOT count, DECLARED outside the limit (HSP-403 AC#2).
///
/// The enforced pool bounds the buffers, workers, streams, parts and queues
/// the data plane owns. What no reservation can name stays outside, and the
/// deployment leaves room for it in `resources.limits`:
///
/// - the SDK's and the TLS layer's own read windows per connection,
/// - hyper's per-connection framing buffers,
/// - the allocator's overhead and fragmentation,
/// - the verdict registry (`MAX_VALIDATION_VERDICTS` keys),
/// - the tokio runtime's own task stacks.
pub const THE_DECLARED_UNBUDGETED_MARGIN_BYTES: usize = 64 * 1024 * 1024;

/// Why the joint data-plane budget refused admission (HSP-403).
///
/// Every variant is FINITE and TYPED, and every one of them answers BEFORE
/// any byte is assigned: `Exceeds*` means retrying cannot make it fit
/// (`413`), the saturations mean the capacity is busy and says when to come
/// back (`503` + `Retry-After`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataPlaneRefusal {
    /// A single need is above the class cap or the pool: no wait fits it.
    ExceedsBudget { class: BudgetClass },
    /// The class stayed saturated past the backpressure wait window.
    ClassSaturated {
        class: BudgetClass,
        retry_after_secs: u64,
    },
    /// The joint pool stayed saturated past the backpressure wait window.
    PoolSaturated { retry_after_secs: u64 },
    /// The account holds its share of live leases. The same answer for
    /// every account, it says nothing about whether any blob exists, and
    /// the authorization was and stays a per-request judgment.
    AccountSaturated { retry_after_secs: u64 },
    /// A single staging need is above the declared spool ceiling.
    SpoolExceeds,
    /// The staging disk stayed saturated past the backpressure wait window.
    SpoolSaturated { retry_after_secs: u64 },
}

impl DataPlaneRefusal {
    /// Whether the need itself cannot fit (`413`), no matter the wait.
    pub fn is_too_large(&self) -> bool {
        matches!(self, Self::ExceedsBudget { .. } | Self::SpoolExceeds)
    }

    /// The `Retry-After` the saturations advertise; `None` for the
    /// too-large family.
    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            Self::ExceedsBudget { .. } | Self::SpoolExceeds => None,
            Self::ClassSaturated {
                retry_after_secs, ..
            }
            | Self::PoolSaturated { retry_after_secs }
            | Self::AccountSaturated { retry_after_secs }
            | Self::SpoolSaturated { retry_after_secs } => Some(*retry_after_secs),
        }
    }

    /// The refusal an upload-class [`UploadBudgetRefusal`] maps to: the
    /// standalone budgets speak the upload vocabulary and the joint
    /// handlers translate.
    fn of_upload_refusal(error: UploadBudgetRefusal) -> Self {
        match error {
            UploadBudgetRefusal::ExceedsBudget => Self::ExceedsBudget {
                class: BudgetClass::Upload,
            },
            UploadBudgetRefusal::Saturated { retry_after_secs } => {
                Self::PoolSaturated { retry_after_secs }
            }
        }
    }
}

impl std::fmt::Display for DataPlaneRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ExceedsBudget { class } => write!(
                formatter,
                "the request needs more {} capacity than the {} class of the \
                 server's in-flight budget holds",
                class.as_str(),
                class.as_str()
            ),
            Self::ClassSaturated { class, .. } => write!(
                formatter,
                "the {} class of the server's in-flight budget is temporarily \
                 saturated; retry later",
                class.as_str()
            ),
            Self::PoolSaturated { .. } => formatter.write_str(
                "the server's in-flight memory budget is temporarily \
                 saturated; retry later",
            ),
            Self::AccountSaturated { .. } => formatter.write_str(
                "this account's share of the server's capacity is \
                 temporarily saturated; retry later",
            ),
            Self::SpoolExceeds => formatter.write_str(
                "the staging need exceeds the server's declared staging disk \
                 budget",
            ),
            Self::SpoolSaturated { .. } => formatter.write_str(
                "the server's staging disk budget is temporarily saturated; \
                 retry later",
            ),
        }
    }
}

impl std::error::Error for DataPlaneRefusal {}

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

/// The release of one account's lease: the counter goes back when the
/// lease dies, whatever way it dies.
#[derive(Debug)]
struct AccountReleaser {
    accounts: Arc<std::sync::Mutex<std::collections::HashMap<String, usize>>>,
    key: String,
}

impl Drop for AccountReleaser {
    fn drop(&mut self) {
        let mut accounts = self
            .accounts
            .lock()
            .expect("the account registry is never poisoned past a panic-free lock");
        if let Some(count) = accounts.get_mut(&self.key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                accounts.remove(&self.key);
            }
        }
    }
}

/// The joint classes of the per-replica data plane (HSP-403).
///
/// ONE pool —the very semaphore the upload admission draws— serves every
/// class; each class is gated on top of it by its own turns and, where the
/// class has a share, by its own byte cap. The acquisition order is fixed
/// (class turns, class bytes, pool), the same single-phase shape the
/// upload admission already uses, so no class can hold a permit while
/// waiting for a class another holder waits on: there is no cycle.
#[derive(Debug)]
struct JointPlane {
    limits: DataPlaneLimits,
    /// The joint pool: the SAME semaphore the upload admission draws.
    pool: Arc<Semaphore>,
    acquire_timeout: Duration,
    retry_after_secs: u64,
    /// The validation CPU turns.
    validation_slots: Arc<Semaphore>,
    /// The live staging streams.
    multipart_sessions: Arc<Semaphore>,
    /// The multipart class's byte share (parts pending + the one being built).
    multipart_bytes: Arc<Semaphore>,
    /// The maintenance turns.
    maintenance_transfers: Arc<Semaphore>,
    /// The maintenance class's byte share: a share of the pool, never the whole.
    maintenance_bytes: Arc<Semaphore>,
    /// The staging disk ceiling; `None` is the declared unlimited.
    spool: Option<Arc<Semaphore>>,
    /// The live leases per account, behind one lock: admission and release
    /// are one atomic fact.
    accounts: Arc<std::sync::Mutex<std::collections::HashMap<String, usize>>>,
    /// Live leases per account; `0` is the declared unlimited.
    max_concurrent_per_account: usize,
}

impl JointPlane {
    fn new(
        limits: DataPlaneLimits,
        pool: Arc<Semaphore>,
        acquire_timeout: Duration,
        retry_after_secs: u64,
    ) -> Self {
        assert!(
            limits.max_concurrent_validations > 0
                && limits.max_multipart_sessions > 0
                && limits.max_maintenance_transfers > 0,
            "the joint classes keep at least one turn each; the configuration \
             validation refuses zeros"
        );
        assert!(
            limits.max_multipart_bytes > 0
                && limits.max_multipart_bytes <= u32::MAX as usize
                && limits.max_maintenance_bytes > 0
                && limits.max_maintenance_bytes <= u32::MAX as usize,
            "the class byte caps hold at least one permit and fit the \
             semaphore's range; the configuration validation refuses the rest"
        );
        let (validations, sessions, multipart, transfers, maintenance) = (
            limits.max_concurrent_validations,
            limits.max_multipart_sessions,
            limits.max_multipart_bytes,
            limits.max_maintenance_transfers,
            limits.max_maintenance_bytes,
        );
        Self {
            validation_slots: Arc::new(Semaphore::new(validations)),
            multipart_sessions: Arc::new(Semaphore::new(sessions)),
            multipart_bytes: Arc::new(Semaphore::new(multipart)),
            maintenance_transfers: Arc::new(Semaphore::new(transfers)),
            maintenance_bytes: Arc::new(Semaphore::new(maintenance)),
            spool: (limits.max_spool_bytes > 0).then(|| {
                Arc::new(Semaphore::new(
                    // The spool counts in 1 MiB chunks:
                    // a byte-counted ceiling above u32::MAX would make the
                    // permit conversion refuse every larger single
                    // admission before the ceiling had a word.
                    limits
                        .max_spool_bytes
                        .div_ceil(crate::upload_budget::THE_SPOOL_PERMIT_BYTES),
                ))
            }),
            accounts: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            max_concurrent_per_account: limits.max_concurrent_per_account,
            limits,
            pool,
            acquire_timeout,
            retry_after_secs,
        }
    }

    /// The deadline every stage of one acquisition shares.
    fn the_deadline(&self) -> Instant {
        Instant::now() + self.acquire_timeout
    }

    /// The account's admission, or its typed saturation: one atomic fact
    /// behind one lock. The unlimited declaration does not even count.
    fn the_account_admission(&self, account: &str) -> Result<AccountReleaser, DataPlaneRefusal> {
        if self.max_concurrent_per_account == 0 {
            return Ok(AccountReleaser {
                accounts: Arc::clone(&self.accounts),
                key: String::new(),
            });
        }
        let mut accounts = self
            .accounts
            .lock()
            .expect("the account registry is never poisoned past a panic-free lock");
        let count = accounts.entry(account.to_string()).or_insert(0);
        if *count >= self.max_concurrent_per_account {
            return Err(DataPlaneRefusal::AccountSaturated {
                retry_after_secs: self.retry_after_secs,
            });
        }
        *count += 1;
        drop(accounts);
        Ok(AccountReleaser {
            accounts: Arc::clone(&self.accounts),
            key: account.to_string(),
        })
    }

    /// One class-stage acquisition — one turn, or `permits` bytes of the
    /// class's share — under the shared deadline.
    async fn the_class_permit(
        &self,
        semaphore: &Arc<Semaphore>,
        permits: u32,
        class: BudgetClass,
        deadline: Instant,
    ) -> Result<OwnedSemaphorePermit, DataPlaneRefusal> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return semaphore
                .clone()
                .try_acquire_many_owned(permits)
                .map_err(|_| DataPlaneRefusal::ClassSaturated {
                    class,
                    retry_after_secs: self.retry_after_secs,
                });
        }
        if permits == 1 {
            match tokio::time::timeout(remaining, semaphore.clone().acquire_owned()).await {
                Ok(Ok(permit)) => Ok(permit),
                Ok(Err(_)) | Err(_) => Err(DataPlaneRefusal::ClassSaturated {
                    class,
                    retry_after_secs: self.retry_after_secs,
                }),
            }
        } else {
            match tokio::time::timeout(remaining, semaphore.clone().acquire_many_owned(permits))
                .await
            {
                Ok(Ok(permit)) => Ok(permit),
                Ok(Err(_)) | Err(_) => Err(DataPlaneRefusal::ClassSaturated {
                    class,
                    retry_after_secs: self.retry_after_secs,
                }),
            }
        }
    }

    /// One pool-stage acquisition under the shared deadline.
    async fn the_pool_permit(
        &self,
        permits: u32,
        deadline: Instant,
    ) -> Result<OwnedSemaphorePermit, DataPlaneRefusal> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return self
                .pool
                .clone()
                .try_acquire_many_owned(permits)
                .map_err(|_| DataPlaneRefusal::PoolSaturated {
                    retry_after_secs: self.retry_after_secs,
                });
        }
        match tokio::time::timeout(remaining, self.pool.clone().acquire_many_owned(permits)).await {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(_)) | Err(_) => Err(DataPlaneRefusal::PoolSaturated {
                retry_after_secs: self.retry_after_secs,
            }),
        }
    }

    /// The validation CPU turn and its buffer bytes, in the fixed order.
    async fn acquire_validation(
        &self,
        bytes_needed: usize,
    ) -> Result<BudgetLease, DataPlaneRefusal> {
        let permits = u32::try_from(bytes_needed).map_err(|_| DataPlaneRefusal::ExceedsBudget {
            class: BudgetClass::Validation,
        })?;
        if permits as usize > self.limits.per_replica_bytes {
            return Err(DataPlaneRefusal::ExceedsBudget {
                class: BudgetClass::Validation,
            });
        }
        let deadline = self.the_deadline();
        let class_slot = self
            .the_class_permit(&self.validation_slots, 1, BudgetClass::Validation, deadline)
            .await?;
        let pool = match self.the_pool_permit(permits, deadline).await {
            Ok(permit) => permit,
            Err(error) => {
                drop(class_slot);
                return Err(error);
            }
        };
        Ok(BudgetLease {
            _slot: None,
            pool: Some(pool),
            _class_slot: Some(class_slot),
            class_bytes: None,
            _spool: None,
            _account: None,
            reserved: permits as usize,
        })
    }

    /// The maintenance turns and its byte share, in the fixed order: a
    /// sweep past the share is refused before any byte, and the share is
    /// never the whole pool, so interactive traffic keeps its room.
    async fn acquire_maintenance(
        &self,
        bytes_needed: usize,
    ) -> Result<BudgetLease, DataPlaneRefusal> {
        let permits = u32::try_from(bytes_needed).map_err(|_| DataPlaneRefusal::ExceedsBudget {
            class: BudgetClass::Maintenance,
        })?;
        if permits as usize > self.limits.max_maintenance_bytes {
            return Err(DataPlaneRefusal::ExceedsBudget {
                class: BudgetClass::Maintenance,
            });
        }
        let deadline = self.the_deadline();
        let class_slot = self
            .the_class_permit(
                &self.maintenance_transfers,
                1,
                BudgetClass::Maintenance,
                deadline,
            )
            .await?;
        let class_bytes = match self
            .the_class_permit(
                &self.maintenance_bytes,
                permits,
                BudgetClass::Maintenance,
                deadline,
            )
            .await
        {
            Ok(permit) => permit,
            Err(error) => {
                drop(class_slot);
                return Err(error);
            }
        };
        let pool = match self.the_pool_permit(permits, deadline).await {
            Ok(permit) => permit,
            Err(error) => {
                drop(class_bytes);
                drop(class_slot);
                return Err(error);
            }
        };
        Ok(BudgetLease {
            _slot: None,
            pool: Some(pool),
            _class_slot: Some(class_slot),
            class_bytes: Some(class_bytes),
            _spool: None,
            _account: None,
            reserved: permits as usize,
        })
    }

    /// The download's chunk lease: the joint pool with the account's
    /// fairness, no upload turn involved. Streaming never over-reserves
    /// the logical size: the lease names the chunk in flight.
    async fn acquire_download(
        &self,
        bytes_needed: usize,
        account: Option<&str>,
    ) -> Result<BudgetLease, DataPlaneRefusal> {
        let permits = u32::try_from(bytes_needed).map_err(|_| DataPlaneRefusal::ExceedsBudget {
            class: BudgetClass::Download,
        })?;
        if permits as usize > self.limits.per_replica_bytes {
            return Err(DataPlaneRefusal::ExceedsBudget {
                class: BudgetClass::Download,
            });
        }
        let account_releaser = match account {
            Some(account) => Some(self.the_account_admission(account)?),
            None => None,
        };
        let deadline = self.the_deadline();
        let pool = match self.the_pool_permit(permits, deadline).await {
            Ok(permit) => permit,
            Err(error) => {
                drop(account_releaser);
                return Err(error);
            }
        };
        Ok(BudgetLease {
            _slot: None,
            pool: Some(pool),
            _class_slot: None,
            class_bytes: None,
            _spool: None,
            _account: account_releaser,
            reserved: permits as usize,
        })
    }

    /// Bytes only (HSP-506): the joint pool's RAM for one allocation,
    /// with no class turn, no account slot and no upload slot. The
    /// verified-read gate's buffer reservations draw here, so a
    /// download frame never depends on the upload turnstile.
    async fn acquire_buffer_bytes(
        &self,
        bytes_needed: usize,
    ) -> Result<BudgetLease, DataPlaneRefusal> {
        let permits = u32::try_from(bytes_needed).map_err(|_| DataPlaneRefusal::ExceedsBudget {
            class: BudgetClass::Download,
        })?;
        if permits as usize > self.limits.per_replica_bytes {
            return Err(DataPlaneRefusal::ExceedsBudget {
                class: BudgetClass::Download,
            });
        }
        if permits == 0 {
            return Ok(BudgetLease {
                _slot: None,
                pool: None,
                _class_slot: None,
                class_bytes: None,
                _spool: None,
                _account: None,
                reserved: 0,
            });
        }
        let deadline = self.the_deadline();
        let pool = self.the_pool_permit(permits, deadline).await?;
        Ok(BudgetLease {
            _slot: None,
            pool: Some(pool),
            _class_slot: None,
            class_bytes: None,
            _spool: None,
            _account: None,
            reserved: permits as usize,
        })
    }

    /// One live staging stream, or the typed saturation: sync, because the
    /// store's session opens on its own path and the refusal must be
    /// finite and named before the store is touched.
    fn try_multipart_session(&self) -> Result<BudgetLease, DataPlaneRefusal> {
        let class_slot = self
            .multipart_sessions
            .clone()
            .try_acquire_owned()
            .map_err(|_| DataPlaneRefusal::ClassSaturated {
                class: BudgetClass::Multipart,
                retry_after_secs: self.retry_after_secs,
            })?;
        Ok(BudgetLease {
            _slot: None,
            pool: None,
            _class_slot: Some(class_slot),
            class_bytes: None,
            _spool: None,
            _account: None,
            reserved: 0,
        })
    }

    /// The bytes of one part — the one being built, or the one flying —
    /// under the multipart class's share: sync for the store's seam.
    fn try_multipart_bytes(&self, bytes_needed: usize) -> Option<BudgetLease> {
        let permits = u32::try_from(bytes_needed).ok()?;
        if permits as usize > self.limits.max_multipart_bytes {
            return None;
        }
        let class_bytes = self
            .multipart_bytes
            .clone()
            .try_acquire_many_owned(permits)
            .ok()?;
        let pool = self.pool.clone().try_acquire_many_owned(permits).ok()?;
        Some(BudgetLease {
            _slot: None,
            pool: Some(pool),
            _class_slot: None,
            class_bytes: Some(class_bytes),
            _spool: None,
            _account: None,
            reserved: permits as usize,
        })
    }

    /// The multipart class's bytes, with the budget's bounded wait: the
    /// async shape for callers that can await.
    async fn acquire_multipart_bytes(
        &self,
        bytes_needed: usize,
    ) -> Result<BudgetLease, DataPlaneRefusal> {
        let permits = u32::try_from(bytes_needed).map_err(|_| DataPlaneRefusal::ExceedsBudget {
            class: BudgetClass::Multipart,
        })?;
        if permits as usize > self.limits.max_multipart_bytes {
            return Err(DataPlaneRefusal::ExceedsBudget {
                class: BudgetClass::Multipart,
            });
        }
        let deadline = self.the_deadline();
        let class_bytes = self
            .the_class_permit(
                &self.multipart_bytes,
                permits,
                BudgetClass::Multipart,
                deadline,
            )
            .await?;
        let pool = match self.the_pool_permit(permits, deadline).await {
            Ok(permit) => permit,
            Err(error) => {
                drop(class_bytes);
                return Err(error);
            }
        };
        Ok(BudgetLease {
            _slot: None,
            pool: Some(pool),
            _class_slot: None,
            class_bytes: Some(class_bytes),
            _spool: None,
            _account: None,
            reserved: permits as usize,
        })
    }

    /// The staging disk gate: its OWN budget, not the RAM pool. `None` is
    /// the declared unlimited.
    ///
    /// The admission is decided in BYTES against the declared ceiling, and
    /// only then converted to the semaphore's 1 MiB chunks
    /// ([`THE_SPOOL_PERMIT_BYTES`]): a need the
    /// ceiling holds is never refused by the permit conversion, and a need
    /// past the ceiling is refused before anything is staged.
    async fn acquire_spool(&self, bytes_needed: usize) -> Result<BudgetLease, DataPlaneRefusal> {
        let Some(spool) = &self.spool else {
            return Ok(BudgetLease {
                _slot: None,
                pool: None,
                _class_slot: None,
                class_bytes: None,
                _spool: None,
                _account: None,
                reserved: 0,
            });
        };
        if bytes_needed > self.limits.max_spool_bytes {
            return Err(DataPlaneRefusal::SpoolExceeds);
        }
        let permits = u32::try_from(bytes_needed.div_ceil(THE_SPOOL_PERMIT_BYTES))
            .map_err(|_| DataPlaneRefusal::SpoolExceeds)?;
        let remaining = self.acquire_timeout;
        let permit = if remaining.is_zero() {
            spool.clone().try_acquire_many_owned(permits).map_err(|_| {
                DataPlaneRefusal::SpoolSaturated {
                    retry_after_secs: self.retry_after_secs,
                }
            })?
        } else {
            match tokio::time::timeout(remaining, spool.clone().acquire_many_owned(permits)).await {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) | Err(_) => {
                    return Err(DataPlaneRefusal::SpoolSaturated {
                        retry_after_secs: self.retry_after_secs,
                    });
                }
            }
        };
        Ok(BudgetLease {
            _slot: None,
            pool: None,
            _class_slot: None,
            class_bytes: None,
            _spool: Some(permit),
            _account: None,
            // The lease names BYTES, even though the semaphore counts
            // 1 MiB chunks: every reader of the reservation speaks bytes.
            reserved: bytes_needed,
        })
    }
}

/// RAII reservation across the joint classes: the upload slot of the
/// standalone fallback, the joint pool's bytes, the class's turns and
/// share, the staging disk permit, and the account's fairness slot — all
/// of them return when the lease dies, on normal exit, error, panic or
/// mid-flight cancellation, and none of them releases early.
#[derive(Debug)]
pub struct BudgetLease {
    /// Held for its RAII: the upload slot of the standalone fallback.
    _slot: Option<OwnedSemaphorePermit>,
    pool: Option<OwnedSemaphorePermit>,
    /// Held for its RAII: the class's own turn.
    _class_slot: Option<OwnedSemaphorePermit>,
    class_bytes: Option<OwnedSemaphorePermit>,
    /// Held for its RAII: the staging disk permit.
    _spool: Option<OwnedSemaphorePermit>,
    /// Held for its RAII: the account's fairness slot.
    _account: Option<AccountReleaser>,
    reserved: usize,
}

impl BudgetLease {
    /// The bytes this lease names.
    pub fn reserved_bytes(&self) -> usize {
        self.reserved
    }

    /// Releases `amount` bytes back to the joint pool early, waking
    /// waiters as soon as an intermediate buffer dies. The class's turns
    /// and the account's slot stay held: the lease is still alive.
    pub fn release_bytes(&mut self, amount: usize) {
        if amount == 0 {
            return;
        }
        let amount = amount.min(self.reserved);
        let Some(pool) = self.pool.as_mut() else {
            return;
        };
        let held = pool.num_permits();
        if amount >= held {
            self.pool = None;
        } else if let Some(released) = pool.split(amount) {
            drop(released);
        }
        if let Some(class_bytes) = self.class_bytes.as_mut() {
            let held = class_bytes.num_permits();
            if amount >= held {
                self.class_bytes = None;
            } else if let Some(released) = class_bytes.split(amount) {
                drop(released);
            }
        }
        self.reserved -= amount;
    }

    /// The lease of a standalone admission: the upload slot and the pool
    /// bytes of the plain `acquire`.
    fn of_upload(lease: UploadLease) -> Self {
        let reserved = lease.reserved_bytes();
        Self {
            _slot: Some(lease._slot),
            pool: lease.bytes,
            _class_slot: None,
            class_bytes: None,
            _spool: None,
            _account: None,
            reserved,
        }
    }
}

/// A reservation that can travel into a blocking worker (HSP-388 REV-03,
/// extended by HSP-403 to every class lease): the lease and the buffer it
/// names die together, inside the worker, never in the cancelled future.
pub trait TransferLease: Send + 'static {
    /// The bytes currently reserved by this lease.
    fn the_reserved_bytes(&self) -> usize;

    /// Releases `amount` bytes back early as intermediate buffers die.
    fn shrink(&mut self, amount: usize);
}

impl TransferLease for UploadLease {
    fn the_reserved_bytes(&self) -> usize {
        self.reserved_bytes()
    }

    fn shrink(&mut self, amount: usize) {
        self.release_bytes(amount);
    }
}

impl TransferLease for BudgetLease {
    fn the_reserved_bytes(&self) -> usize {
        self.reserved_bytes()
    }

    fn shrink(&mut self, amount: usize) {
        self.release_bytes(amount);
    }
}

/// The verified reads (HSP-405) draw THIS budget, they do not declare a
/// new one (HSP-403): the buffer of the small route comes from the joint
/// RAM pool, the private spool of the large route from the staging disk
/// gate, and both leases die with the verified content. A buffer
/// reservation names BYTES ONLY (HSP-506): no upload slot, no class
/// turn -- a download frame with RAM free never waits on the upload
/// turnstile.
#[derive(Debug)]
struct VerifiedBufferLease(BudgetLease);

impl TransferLease for VerifiedBufferLease {
    fn the_reserved_bytes(&self) -> usize {
        self.0.reserved_bytes()
    }

    fn shrink(&mut self, amount: usize) {
        self.0.release_bytes(amount);
    }
}

impl hodei_hub::verified_read::VerifiedLease for VerifiedBufferLease {}

/// The spool lease of a verified read: the staging disk permit of the
/// joint plane, held for as long as the verified content lives.
#[derive(Debug)]
struct VerifiedSpoolLease(BudgetLease);

impl TransferLease for VerifiedSpoolLease {
    fn the_reserved_bytes(&self) -> usize {
        self.0.the_reserved_bytes()
    }

    fn shrink(&mut self, amount: usize) {
        self.0.shrink(amount);
    }
}

impl hodei_hub::verified_read::VerifiedLease for VerifiedSpoolLease {}

#[async_trait::async_trait]
impl hodei_hub::verified_read::VerifiedReadGate for UploadBudget {
    async fn acquire_buffer(
        &self,
        bytes: u64,
    ) -> Result<
        Box<dyn hodei_hub::verified_read::VerifiedLease>,
        hodei_hub::verified_read::SpoolRefusal,
    > {
        use hodei_hub::verified_read::SpoolRefusal;
        let bytes = usize::try_from(bytes).map_err(|_| SpoolRefusal::Exceeds)?;
        // Bytes only (HSP-506): the gate lends RAM, never an operation
        // turn. Transport chunks and download frames draw here; the
        // upload slots stay with the uploads that own them.
        match self.acquire_buffer_bytes(bytes).await {
            Ok(lease) => Ok(Box::new(VerifiedBufferLease(lease))),
            Err(DataPlaneRefusal::ExceedsBudget { .. } | DataPlaneRefusal::SpoolExceeds) => {
                Err(SpoolRefusal::Exceeds)
            }
            Err(other) => Err(SpoolRefusal::Saturated {
                retry_after_secs: other.retry_after_secs(),
            }),
        }
    }

    async fn acquire_spool(
        &self,
        bytes: u64,
    ) -> Result<
        Box<dyn hodei_hub::verified_read::VerifiedLease>,
        hodei_hub::verified_read::SpoolRefusal,
    > {
        use hodei_hub::verified_read::SpoolRefusal;
        let bytes = usize::try_from(bytes).map_err(|_| SpoolRefusal::Exceeds)?;
        // This lease names DISK only. The RAM of the classic spool is
        // reserved per allocation through `acquire_buffer` by the hub:
        // one transport chunk while the verification streams, and one
        // reservation of exactly the frame's length for every serving
        // allocation, held by the frame's own Bytes owner. A single
        // chunk merged into this lease counted every retained frame
        // under one 64 KiB permit, whatever bytes stayed alive. The
        // spool ceiling stays a disk arithmetic -- its 1 MiB permit
        // conversion is not rewritten here.
        match self.acquire_spool(bytes).await {
            Ok(lease) => Ok(Box::new(VerifiedSpoolLease(lease))),
            Err(refusal) => Err(match refusal {
                DataPlaneRefusal::SpoolExceeds => SpoolRefusal::Exceeds,
                DataPlaneRefusal::SpoolSaturated { retry_after_secs } => SpoolRefusal::Saturated {
                    retry_after_secs: Some(retry_after_secs),
                },
                other => SpoolRefusal::Saturated {
                    retry_after_secs: other.retry_after_secs(),
                },
            }),
        }
    }
}

/// The closed vocabulary of the saturation notes (HSP-415): the
/// classes whose MEASURED availability can run out. Eight words; the
/// class a deployment declared unlimited has nothing to run out and
/// names nothing here.
pub const THE_SATURATION_NOTES: [&str; 8] = [
    "upload_slots",
    "pool",
    "validation_slots",
    "multipart_sessions",
    "multipart_bytes",
    "maintenance_transfers",
    "maintenance_bytes",
    "spool",
];

/// One saturation note, from the closed vocabulary: the fact that a
/// class's measured availability reached zero at the pulse's instant.
/// It is a fact of the instant, never a throughput claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaturationNote {
    /// The upload turnstile has no slot left.
    UploadSlots,
    /// The joint pool has no byte permit left.
    Pool,
    /// The validation class has no turn left.
    ValidationSlots,
    /// The sessions class admits no staging stream more.
    MultipartSessions,
    /// The multipart class's byte share is spent.
    MultipartBytes,
    /// The maintenance class has no transfer turn left.
    MaintenanceTransfers,
    /// The maintenance class's byte share is spent.
    MaintenanceBytes,
    /// The staging disk gate has no byte permit left.
    Spool,
}

impl SaturationNote {
    /// The word of the bounded vocabulary.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::UploadSlots => "upload_slots",
            Self::Pool => "pool",
            Self::ValidationSlots => "validation_slots",
            Self::MultipartSessions => "multipart_sessions",
            Self::MultipartBytes => "multipart_bytes",
            Self::MaintenanceTransfers => "maintenance_transfers",
            Self::MaintenanceBytes => "maintenance_bytes",
            Self::Spool => "spool",
        }
    }
}

/// The staging disk's reading: the DECLARED ceiling next to the
/// MEASURED availability. `available_bytes` is `None` when the
/// deployment declared the spool unlimited -- there is no permit to
/// read, and unlimited is shown as unlimited, never as zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpoolPulse {
    /// The declared staging ceiling in bytes; `0` is the DECLARED
    /// unlimited.
    pub declared_limit_bytes: usize,
    /// The measured free staging bytes; `None` when the deployment
    /// declared the spool unlimited.
    pub available_bytes: Option<usize>,
}

/// The pulse of the budget at one instant (HSP-415): the MEASURED
/// availability of the pool, the upload slots and every joint class,
/// next to the DECLARED bounds they live under. Facts for the data
/// plane's diagnostic; no throughput is certified here, and nothing
/// that was not measured is claimed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetPulse {
    /// Whether the joint classes are active.
    pub joint: bool,
    /// The declared profile the resolution came from, when joint.
    pub profile: Option<&'static str>,
    /// The declared per-replica pool, when joint.
    pub per_replica_bytes: Option<usize>,
    /// The declared replicas, when joint.
    pub replicas: Option<u32>,
    /// The declared deployment ceiling: per replica TIMES replicas.
    /// Exposed, never enforced.
    pub deployment_ceiling_bytes: Option<usize>,
    /// The MEASURED free bytes of the joint pool (the upload
    /// admission's own semaphore).
    pub available_pool_bytes: usize,
    /// The MEASURED free upload slots.
    pub available_upload_slots: usize,
    /// The MEASURED free validation turns, when joint.
    pub available_validation_slots: Option<usize>,
    /// The MEASURED free staging streams, when joint.
    pub available_multipart_sessions: Option<usize>,
    /// The MEASURED free bytes of the multipart class's share, when
    /// joint.
    pub available_multipart_bytes: Option<usize>,
    /// The MEASURED free maintenance turns, when joint.
    pub available_maintenance_transfers: Option<usize>,
    /// The MEASURED free bytes of the maintenance class's share, when
    /// joint.
    pub available_maintenance_bytes: Option<usize>,
    /// The staging disk's reading, when joint.
    pub spool: Option<SpoolPulse>,
    /// The recorded validation verdicts (the bounded registry).
    pub recorded_verdicts: usize,
    /// Successful admission durations from the same retained budget instance.
    pub admission_histograms: AdmissionHistogramsPulse,
}

impl BudgetPulse {
    /// The classes whose MEASURED availability reached zero at this
    /// instant; empty when every measured permit is in place. Only the
    /// measured availability names a saturation: the declared bounds
    /// never do.
    pub fn the_saturation(&self) -> Vec<SaturationNote> {
        let mut notes = Vec::new();
        if self.available_upload_slots == 0 {
            notes.push(SaturationNote::UploadSlots);
        }
        if self.available_pool_bytes == 0 {
            notes.push(SaturationNote::Pool);
        }
        if self.available_validation_slots == Some(0) {
            notes.push(SaturationNote::ValidationSlots);
        }
        if self.available_multipart_sessions == Some(0) {
            notes.push(SaturationNote::MultipartSessions);
        }
        if self.available_multipart_bytes == Some(0) {
            notes.push(SaturationNote::MultipartBytes);
        }
        if self.available_maintenance_transfers == Some(0) {
            notes.push(SaturationNote::MaintenanceTransfers);
        }
        if self.available_maintenance_bytes == Some(0) {
            notes.push(SaturationNote::MaintenanceBytes);
        }
        if let Some(spool) = &self.spool
            && spool.available_bytes == Some(0)
        {
            notes.push(SaturationNote::Spool);
        }
        notes
    }
}

/// Finite inclusive admission-latency bounds, in nanoseconds.
///
/// Decades from one microsecond through ten seconds provide a conventional
/// diagnostic scale, not a measured SLO. The last cumulative count is the
/// additional infinite bucket, represented separately from these finite bounds.
pub const ADMISSION_BUCKET_UPPER_BOUNDS_NS: [u64; 8] = [
    1_000,
    10_000,
    100_000,
    1_000_000,
    10_000_000,
    100_000_000,
    1_000_000_000,
    10_000_000_000,
];

/// One retained recorder's successful-admission observations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionHistogramSnapshot {
    /// Number of successfully recorded admissions, not transfers or attempts.
    pub count: u64,
    /// Sum of their measured admission durations in nanoseconds.
    pub sum_ns: u64,
    /// Inclusive cumulative finite buckets followed by the infinite bucket.
    pub cumulative_counts: [u64; ADMISSION_BUCKET_UPPER_BOUNDS_NS.len() + 1],
    /// False once any sample was omitted through contention or numeric limits.
    pub complete: bool,
}

/// The two closed operations observed by this budget, without identity labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionHistogramsPulse {
    /// Validation admission, or no reading when its recorder cannot be read.
    pub validation: Option<AdmissionHistogramSnapshot>,
    /// Maintenance admission, or no reading when its recorder cannot be read.
    pub maintenance: Option<AdmissionHistogramSnapshot>,
}

#[derive(Debug, Default)]
struct AdmissionHistogramValues {
    count: u64,
    sum_ns: u64,
    cumulative_counts: [u64; ADMISSION_BUCKET_UPPER_BOUNDS_NS.len() + 1],
}

#[derive(Debug, Default)]
struct AdmissionHistogram {
    values: Mutex<AdmissionHistogramValues>,
    incomplete: AtomicBool,
}

impl AdmissionHistogram {
    fn record(&self, duration: Duration) {
        // Never wait for telemetry or retain its lock across an await. A failed
        // observation cannot change the admission result or invent a zero.
        let Ok(mut values) = self.values.try_lock() else {
            self.incomplete.store(true, Ordering::Relaxed);
            return;
        };
        let Some((count, sum_ns, cumulative_counts)) = (|| {
            let nanos = u64::try_from(duration.as_nanos()).ok()?;
            let count = values.count.checked_add(1)?;
            let sum_ns = values.sum_ns.checked_add(nanos)?;
            let mut buckets = values.cumulative_counts;
            for (bucket, bound) in buckets.iter_mut().zip(ADMISSION_BUCKET_UPPER_BOUNDS_NS) {
                if nanos <= bound {
                    *bucket = bucket.checked_add(1)?;
                }
            }
            let infinite = buckets.last_mut()?;
            *infinite = infinite.checked_add(1)?;
            Some((count, sum_ns, buckets))
        })() else {
            // Commit the entire observation or none of it: even overflow must
            // leave count, sum and buckets describing the same retained samples.
            self.incomplete.store(true, Ordering::Relaxed);
            return;
        };
        values.count = count;
        values.sum_ns = sum_ns;
        values.cumulative_counts = cumulative_counts;
    }

    fn snapshot(&self) -> Option<AdmissionHistogramSnapshot> {
        let values = self.values.try_lock().ok()?;
        Some(AdmissionHistogramSnapshot {
            count: values.count,
            sum_ns: values.sum_ns,
            cumulative_counts: values.cumulative_counts,
            complete: !self.incomplete.load(Ordering::Relaxed),
        })
    }
}

#[derive(Debug, Default)]
struct AdmissionHistograms {
    validation: AdmissionHistogram,
    maintenance: AdmissionHistogram,
}

impl AdmissionHistograms {
    fn snapshot(&self) -> AdmissionHistogramsPulse {
        AdmissionHistogramsPulse {
            validation: self.validation.snapshot(),
            maintenance: self.maintenance.snapshot(),
        }
    }
}

#[cfg(test)]
mod admission_histogram_tests {
    use super::*;
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };

    fn limits(timeout: Duration) -> UploadBudgetLimits {
        UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 1024,
            max_in_flight_bytes: 1024,
            max_concurrent_uploads: 1,
            acquire_timeout: timeout,
            retry_after_secs: 1,
        }
    }

    fn joint_budget(timeout: Duration) -> UploadBudget {
        UploadBudget::the_joint_budget(
            limits(timeout),
            DataPlaneLimits {
                profile: BudgetProfile::Lean,
                max_concurrent_validations: 1,
                max_multipart_sessions: 1,
                max_multipart_bytes: 256,
                max_maintenance_transfers: 1,
                max_maintenance_bytes: 256,
                max_concurrent_per_account: 0,
                max_spool_bytes: 0,
                replicas: 1,
                per_replica_bytes: 1024,
            },
        )
    }

    fn immediate_validation(budget: &UploadBudget) -> BudgetLease {
        let mut future = Box::pin(budget.acquire_validation(8));
        let mut context = Context::from_waker(Waker::noop());
        match future.as_mut().poll(&mut context) {
            Poll::Ready(Ok(lease)) => lease,
            other => panic!("telemetry must not delay or refuse an available admission: {other:?}"),
        }
    }

    #[test]
    fn inclusive_bounds_sum_and_infinite_bucket_describe_actual_samples() {
        let recorder = AdmissionHistogram::default();
        let samples = [0, 1_000, 1_001, 10_000, 10_001, 10_000_000_001];
        for nanos in samples {
            recorder.record(Duration::from_nanos(nanos));
        }
        let snapshot = recorder.snapshot().unwrap();
        assert_eq!(snapshot.count, samples.len() as u64);
        assert_eq!(snapshot.sum_ns, samples.into_iter().sum::<u64>());
        assert_eq!(snapshot.cumulative_counts, [2, 4, 5, 5, 5, 5, 5, 5, 6]);
        assert!(snapshot.complete);
        for (index, bound) in ADMISSION_BUCKET_UPPER_BOUNDS_NS.into_iter().enumerate() {
            for nanos in [bound - 1, bound, bound + 1] {
                let recorder = AdmissionHistogram::default();
                recorder.record(Duration::from_nanos(nanos));
                let snapshot = recorder.snapshot().unwrap();
                assert_eq!(snapshot.cumulative_counts[index], u64::from(nanos <= bound));
                assert_eq!(*snapshot.cumulative_counts.last().unwrap(), 1);
            }
        }
    }

    #[test]
    fn contended_observation_never_blocks_admission_and_marks_the_omission() {
        let budget = UploadBudget::new(limits(Duration::ZERO));
        let held = budget
            .admission_histograms
            .validation
            .values
            .lock()
            .unwrap();
        let lease = immediate_validation(&budget);
        assert!(
            budget
                .the_budget_pulse()
                .admission_histograms
                .validation
                .is_none()
        );
        drop(held);
        drop(lease);
        let snapshot = budget
            .the_budget_pulse()
            .admission_histograms
            .validation
            .unwrap();
        assert_eq!(snapshot.count, 0);
        assert!(
            !snapshot.complete,
            "zero retained samples must not pretend no admissions occurred"
        );
    }

    #[test]
    fn poisoned_observation_never_refuses_an_available_admission() {
        let budget = UploadBudget::new(limits(Duration::ZERO));
        let recorders = Arc::clone(&budget.admission_histograms);
        assert!(
            std::panic::catch_unwind(move || {
                let _held = recorders.validation.values.lock().unwrap();
                panic!("simulated recorder poison");
            })
            .is_err()
        );
        let lease = immediate_validation(&budget);
        drop(lease);
        assert!(
            budget
                .the_budget_pulse()
                .admission_histograms
                .validation
                .is_none()
        );
        assert_eq!(budget.the_budget_pulse().available_pool_bytes, 1024);
    }

    #[test]
    fn numeric_limits_omit_whole_samples_instead_of_wrapping_or_clamping() {
        for limit in 0..3 {
            let recorder = AdmissionHistogram::default();
            if limit < 2 {
                let mut values = recorder.values.lock().unwrap();
                if limit == 0 {
                    values.count = u64::MAX;
                } else {
                    values.sum_ns = u64::MAX;
                }
            }
            let before = recorder.snapshot().unwrap();
            recorder.record(if limit == 2 {
                Duration::MAX
            } else {
                Duration::from_nanos(1)
            });
            let after = recorder.snapshot().unwrap();
            assert_eq!(after.count, before.count);
            assert_eq!(after.sum_ns, before.sum_ns);
            assert_eq!(after.cumulative_counts, before.cumulative_counts);
            assert!(!after.complete);
        }
    }

    #[tokio::test]
    async fn joint_successes_are_shared_and_size_refusals_do_not_add_samples() {
        let budget = joint_budget(Duration::ZERO);
        let cloned = budget.clone();
        drop(cloned.acquire_validation(8).await.unwrap());
        drop(cloned.acquire_maintenance(8).await.unwrap());
        assert!(budget.acquire_validation(1025).await.is_err());
        assert!(budget.acquire_maintenance(257).await.is_err());
        let pulse = budget.the_budget_pulse();
        assert_eq!(pulse.admission_histograms.validation.unwrap().count, 1);
        assert_eq!(pulse.admission_histograms.maintenance.unwrap().count, 1);
        assert_eq!(pulse.available_pool_bytes, 1024);
        assert_eq!(pulse.available_validation_slots, Some(1));
        assert_eq!(pulse.available_maintenance_transfers, Some(1));
    }

    #[tokio::test]
    async fn cancelled_waiters_and_zero_wait_refusals_leave_no_success_sample() {
        let budget = joint_budget(Duration::from_secs(30));
        let held = budget.acquire(1024).await.unwrap();
        let mut validation = Box::pin(budget.acquire_validation(8));
        std::future::poll_fn(|cx| {
            assert!(validation.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert_eq!(
            budget.the_budget_pulse().available_validation_slots,
            Some(0)
        );
        drop(validation);
        let mut maintenance = Box::pin(budget.acquire_maintenance(8));
        std::future::poll_fn(|cx| {
            assert!(maintenance.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        drop(maintenance);
        drop(held);
        let pulse = budget.the_budget_pulse();
        assert_eq!(pulse.admission_histograms.validation.unwrap().count, 0);
        assert_eq!(pulse.admission_histograms.maintenance.unwrap().count, 0);
        assert_eq!(pulse.available_pool_bytes, 1024);
        assert_eq!(pulse.available_validation_slots, Some(1));
        assert_eq!(pulse.available_maintenance_transfers, Some(1));
        let no_wait = joint_budget(Duration::ZERO);
        let _held = no_wait.acquire(1024).await.unwrap();
        assert!(no_wait.acquire_validation(8).await.is_err());
        assert!(no_wait.acquire_maintenance(8).await.is_err());
        let pulse = no_wait.the_budget_pulse();
        assert_eq!(pulse.admission_histograms.validation.unwrap().count, 0);
        assert_eq!(pulse.admission_histograms.maintenance.unwrap().count, 0);
    }
}

/// Shared process-wide upload memory and concurrency gate.
#[derive(Debug, Clone)]
pub struct UploadBudget {
    limits: UploadBudgetLimits,
    slots: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    validations: Arc<std::sync::Mutex<ValidationRegistry>>,
    admission_histograms: Arc<AdmissionHistograms>,
    /// The joint classes (HSP-403); `None` keeps the standalone budget
    /// every existing consumer and contract knows.
    joint: Option<Arc<JointPlane>>,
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
            admission_histograms: Arc::new(AdmissionHistograms::default()),
            joint: None,
            limits,
        }
    }

    /// Builds the JOINT per-replica budget (HSP-403): the same upload gate
    /// the npm and PyPI contracts know —its `acquire`, its slots and its
    /// pool— plus the joint classes of the rest of the data plane drawn
    /// over the very same pool. The pool semaphore of the upload admission
    /// IS the joint pool: uploads, downloads, validations, multipart parts
    /// and maintenance together can never exceed `max_in_flight_bytes`.
    ///
    /// # Panics
    ///
    /// Panics with the same invariants [`UploadBudget::new`] upholds, and
    /// with the joint invariants the configuration validation guarantees
    /// (every class keeps at least one turn; the class byte caps hold at
    /// least one permit and fit the semaphore's range).
    pub fn the_joint_budget(limits: UploadBudgetLimits, data_plane: DataPlaneLimits) -> Self {
        let mut budget = Self::new(limits.clone());
        let pool = Arc::clone(&budget.bytes);
        let mut data_plane = data_plane;
        if data_plane.per_replica_bytes == 0 {
            // A resolution that names no pool: the budget's own in-flight
            // ceiling IS the per-replica pool.
            data_plane.per_replica_bytes = limits.max_in_flight_bytes;
        }
        budget.joint = Some(Arc::new(JointPlane::new(
            data_plane,
            pool,
            limits.acquire_timeout,
            limits.retry_after_secs,
        )));
        budget
    }

    /// Whether the joint classes are active.
    pub fn is_joint(&self) -> bool {
        self.joint.is_some()
    }

    /// The pulse of the budget at one instant (HSP-415): the MEASURED
    /// availability of the pool, the upload slots and every joint
    /// class, next to the DECLARED bounds they live under. Exposure
    /// only: nothing is enforced here, nothing is inferred -- the
    /// permits are read, the limits are quoted.
    pub fn the_budget_pulse(&self) -> BudgetPulse {
        let joint = self.joint.as_ref();
        BudgetPulse {
            joint: joint.is_some(),
            profile: joint.map(|plane| plane.limits.profile.as_str()),
            per_replica_bytes: joint.map(|plane| plane.limits.per_replica_bytes),
            replicas: joint.map(|plane| plane.limits.replicas),
            deployment_ceiling_bytes: joint.map(|plane| plane.limits.the_deployment_ceiling()),
            available_pool_bytes: self.bytes.available_permits(),
            available_upload_slots: self.slots.available_permits(),
            available_validation_slots: joint
                .map(|plane| plane.validation_slots.available_permits()),
            available_multipart_sessions: joint
                .map(|plane| plane.multipart_sessions.available_permits()),
            available_multipart_bytes: joint.map(|plane| plane.multipart_bytes.available_permits()),
            available_maintenance_transfers: joint
                .map(|plane| plane.maintenance_transfers.available_permits()),
            available_maintenance_bytes: joint
                .map(|plane| plane.maintenance_bytes.available_permits()),
            spool: joint.map(|plane| SpoolPulse {
                declared_limit_bytes: plane.limits.max_spool_bytes,
                available_bytes: plane.spool.as_ref().map(|spool| spool.available_permits()),
            }),
            recorded_verdicts: self.recorded_verdicts(),
            admission_histograms: self.admission_histograms.snapshot(),
        }
    }

    /// The resolved joint limits, when the budget is joint.
    pub fn the_data_plane_limits(&self) -> Option<&DataPlaneLimits> {
        self.joint.as_ref().map(|joint| &joint.limits)
    }

    /// The deployment ceiling: per replica TIMES replicas, EXPOSED for
    /// operators, NEVER a semaphore. A standalone budget does not pretend
    /// to know the deployment it does not live in.
    pub fn the_deployment_ceiling(&self) -> Option<DeploymentCeiling> {
        self.joint.as_ref().map(|joint| DeploymentCeiling {
            per_replica_bytes: self.limits.max_in_flight_bytes,
            replicas: joint.limits.replicas,
        })
    }

    /// Acquires the validation CPU turn and its buffer bytes.
    ///
    /// Joint mode uses a separate validation turn and the shared RAM pool;
    /// isolated mode keeps the existing upload admission. Measures only successful
    /// admission latency, including queueing, never the work done with the lease.
    pub async fn acquire_validation(
        &self,
        bytes_needed: usize,
    ) -> Result<BudgetLease, DataPlaneRefusal> {
        let started = Instant::now();
        let result = match &self.joint {
            None => self
                .acquire(bytes_needed)
                .await
                .map(BudgetLease::of_upload)
                .map_err(DataPlaneRefusal::of_upload_refusal),
            Some(joint) => joint.acquire_validation(bytes_needed).await,
        };
        if result.is_ok() {
            self.admission_histograms
                .validation
                .record(started.elapsed());
        }
        result
    }

    /// Acquires the maintenance transfer turn and its byte share.
    ///
    /// Isolated mode keeps the existing upload admission. Measures only successful
    /// admission latency; refusals, timeouts and cancelled futures add no sample.
    pub async fn acquire_maintenance(
        &self,
        bytes_needed: usize,
    ) -> Result<BudgetLease, DataPlaneRefusal> {
        let started = Instant::now();
        let result = match &self.joint {
            None => self
                .acquire(bytes_needed)
                .await
                .map(BudgetLease::of_upload)
                .map_err(DataPlaneRefusal::of_upload_refusal),
            Some(joint) => joint.acquire_maintenance(bytes_needed).await,
        };
        if result.is_ok() {
            self.admission_histograms
                .maintenance
                .record(started.elapsed());
        }
        result
    }

    /// Bytes only (HSP-506): RAM for one allocation, never an operation
    /// turn. The verified-read gate reserves transport chunks and
    /// retained frames here; uploads keep their slots in [`UploadBudget::acquire`].
    pub async fn acquire_buffer_bytes(
        &self,
        bytes_needed: usize,
    ) -> Result<BudgetLease, DataPlaneRefusal> {
        match &self.joint {
            Some(joint) => joint.acquire_buffer_bytes(bytes_needed).await,
            None => {
                if bytes_needed > self.limits.max_in_flight_bytes {
                    return Err(DataPlaneRefusal::ExceedsBudget {
                        class: BudgetClass::Download,
                    });
                }
                let permits =
                    u32::try_from(bytes_needed).map_err(|_| DataPlaneRefusal::ExceedsBudget {
                        class: BudgetClass::Download,
                    })?;
                if permits == 0 {
                    return Ok(BudgetLease {
                        _slot: None,
                        pool: None,
                        _class_slot: None,
                        class_bytes: None,
                        _spool: None,
                        _account: None,
                        reserved: 0,
                    });
                }
                let retry_after_secs = self.limits.retry_after_secs;
                let pool = if self.limits.acquire_timeout.is_zero() {
                    Arc::clone(&self.bytes)
                        .try_acquire_many_owned(permits)
                        .map_err(|_| DataPlaneRefusal::PoolSaturated { retry_after_secs })?
                } else {
                    let deadline = Instant::now() + self.limits.acquire_timeout;
                    acquire_with_deadline(
                        Arc::clone(&self.bytes),
                        permits,
                        deadline,
                        retry_after_secs,
                    )
                    .await
                    .map_err(|_| DataPlaneRefusal::PoolSaturated { retry_after_secs })?
                };
                Ok(BudgetLease {
                    _slot: None,
                    pool: Some(pool),
                    _class_slot: None,
                    class_bytes: None,
                    _spool: None,
                    _account: None,
                    reserved: permits as usize,
                })
            }
        }
    }

    /// A download's chunk lease (HSP-403): the joint pool under the
    /// account's fairness, never an upload turn. Streaming never
    /// over-reserves the logical size: the lease names the chunk in
    /// flight, exactly the HSP-395 shape. A standalone budget lends the
    /// same bytes-only reservation and does not count accounts
    /// (HSP-506): a download never consumes an upload slot.
    pub async fn acquire_download(
        &self,
        bytes_needed: usize,
        account: Option<&str>,
    ) -> Result<BudgetLease, DataPlaneRefusal> {
        match &self.joint {
            None => self.acquire_buffer_bytes(bytes_needed).await,
            Some(joint) => joint.acquire_download(bytes_needed, account).await,
        }
    }

    /// One live staging stream (HSP-403), or the typed saturation. Sync:
    /// the store's session opens on its own path and the refusal must be
    /// finite and named before the store is touched. A standalone budget
    /// keeps as many sessions as its callers open: the sessions class is
    /// declared unlimited there.
    pub fn try_multipart_session(&self) -> Result<BudgetLease, DataPlaneRefusal> {
        match &self.joint {
            None => Ok(BudgetLease {
                _slot: None,
                pool: None,
                _class_slot: None,
                class_bytes: None,
                _spool: None,
                _account: None,
                reserved: 0,
            }),
            Some(joint) => joint.try_multipart_session(),
        }
    }

    /// The bytes of one multipart part — the one being built, or the one
    /// flying (HSP-403) — under the class's share: sync for the store's
    /// seam, `None` is the typed saturation. A standalone budget draws the
    /// plain pool: the part buffers ARE RAM the budget bounds.
    pub fn try_multipart_bytes(&self, bytes_needed: usize) -> Option<BudgetLease> {
        match &self.joint {
            None => {
                let permits = u32::try_from(bytes_needed).ok()?;
                let pool = self.bytes.clone().try_acquire_many_owned(permits).ok()?;
                Some(BudgetLease {
                    _slot: None,
                    pool: Some(pool),
                    _class_slot: None,
                    class_bytes: None,
                    _spool: None,
                    _account: None,
                    reserved: permits as usize,
                })
            }
            Some(joint) => joint.try_multipart_bytes(bytes_needed),
        }
    }

    /// The multipart class's bytes with the budget's bounded wait: the
    /// async shape for callers that can await.
    pub async fn acquire_multipart_bytes(
        &self,
        bytes_needed: usize,
    ) -> Result<BudgetLease, DataPlaneRefusal> {
        match &self.joint {
            None => self
                .acquire(bytes_needed)
                .await
                .map(BudgetLease::of_upload)
                .map_err(DataPlaneRefusal::of_upload_refusal),
            Some(joint) => joint.acquire_multipart_bytes(bytes_needed).await,
        }
    }

    /// The staging disk gate (HSP-403): its OWN budget, not the RAM pool.
    /// `0` in the joint limits is the declared unlimited, and a standalone
    /// budget declares the same: the local staging of the file store is
    /// counted where it is wired, and declared where it is not.
    pub async fn acquire_spool(
        &self,
        bytes_needed: usize,
    ) -> Result<BudgetLease, DataPlaneRefusal> {
        match &self.joint {
            None => Ok(BudgetLease {
                _slot: None,
                pool: None,
                _class_slot: None,
                class_bytes: None,
                _spool: None,
                _account: None,
                reserved: 0,
            }),
            Some(joint) => joint.acquire_spool(bytes_needed).await,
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
pub async fn with_lease_on_worker<L, T, B>(
    lease: L,
    buffer: B,
    work: impl FnOnce(&B) -> T + Send + 'static,
) -> Result<(T, B, L), tokio::task::JoinError>
where
    L: TransferLease,
    B: Send + 'static,
    T: Send + 'static,
{
    let span = tracing::Span::current();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    tokio::task::spawn_blocking(move || {
        tracing::dispatcher::with_default(&dispatch, || {
            span.in_scope(|| {
                let produced = work(&buffer);
                (produced, buffer, lease)
            })
        })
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

    #[derive(Clone, Default)]
    struct WorkerEvents(Arc<Mutex<Vec<Vec<u64>>>>);

    impl<S> tracing_subscriber::Layer<S> for WorkerEvents
    where
        S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            context: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if event.metadata().target() == "blocking_worker_context_test" {
                let scope = context
                    .event_scope(event)
                    .into_iter()
                    .flatten()
                    .map(|span| span.id().into_u64())
                    .collect();
                self.0.lock().unwrap().push(scope);
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn worker_carries_the_callers_span_and_scoped_dispatcher() {
        use tracing::{Instrument, instrument::WithSubscriber};
        use tracing_subscriber::prelude::*;

        let events = WorkerEvents::default();
        let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(events.clone()));
        let span =
            tracing::dispatcher::with_default(&dispatch, || tracing::info_span!("worker_request"));
        let expected = span.id().expect("enabled span").into_u64();
        let caller_thread = std::thread::current().id();
        let budget = tight_budget(16, 1);
        let lease = budget.acquire(4).await.unwrap();
        let (snapshot, buffer, lease) = tokio::time::timeout(
            Duration::from_secs(5),
            super::with_lease_on_worker(lease, vec![1u8, 2, 3, 4], move |buffer: &Vec<u8>| {
                tracing::info!(target: "blocking_worker_context_test", "worker ran");
                (
                    tracing::Span::current().id().map(|id| id.into_u64()),
                    std::thread::current().id(),
                    buffer.len(),
                )
            })
            .instrument(span)
            .with_subscriber(dispatch),
        )
        .await
        .expect("worker finishes")
        .expect("worker succeeds");
        assert_eq!(
            snapshot.0,
            Some(expected),
            "worker lost the exact caller span"
        );
        assert_ne!(
            snapshot.1, caller_thread,
            "closure runs on the blocking worker"
        );
        assert_eq!(snapshot.2, 4);
        assert_eq!(buffer, [1, 2, 3, 4]);
        assert_eq!(lease.reserved_bytes(), 4);
        assert_eq!(
            *events.0.lock().unwrap(),
            vec![vec![expected]],
            "worker event must reach its scoped subscriber"
        );
        drop(lease);
        assert_eq!(budget.available_bytes(), 16);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn blocking_worker_events_stay_under_the_correlated_request_span() {
        // The HTTP layer builds the request span once at the entrance and
        // carries the normalized correlation id on it. The seam must keep the
        // worker's events under that exact span and its scoped dispatcher, so
        // a blocking worker of a request stays one correlated story.
        use tracing::{Instrument, instrument::WithSubscriber};
        use tracing_subscriber::prelude::*;

        let events = WorkerEvents::default();
        let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(events.clone()));
        let span = tracing::dispatcher::with_default(&dispatch, || {
            tracing::info_span!(
                "http_request",
                method = "PUT",
                uri = "/api/v1/apm/registry",
                correlation_id = "normalized-once"
            )
        });
        let expected = span.id().expect("enabled span").into_u64();
        let budget = tight_budget(16, 1);
        let lease = budget.acquire(4).await.unwrap();
        let (_, buffer, lease) = tokio::time::timeout(
            Duration::from_secs(5),
            super::with_lease_on_worker(lease, vec![1u8, 2, 3, 4], move |buffer: &Vec<u8>| {
                tracing::info!(target: "blocking_worker_context_test", "worker ran");
                tracing::Span::current().id().map(|id| id.into_u64())
            })
            .instrument(span)
            .with_subscriber(dispatch),
        )
        .await
        .expect("worker finishes")
        .expect("worker succeeds");
        assert_eq!(
            *events.0.lock().unwrap(),
            vec![vec![expected]],
            "the worker's event must be attributed under the correlated request span"
        );
        assert_eq!(buffer, [1, 2, 3, 4]);
        assert_eq!(lease.reserved_bytes(), 4);
        drop(lease);
        assert_eq!(budget.available_bytes(), 16);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn aborted_caller_leaves_worker_and_lease_alive_until_worker_finishes() {
        #[derive(Debug)]
        struct ObservedBuffer(Vec<u8>, Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for ObservedBuffer {
            fn drop(&mut self) {
                if let Some(done) = self.1.take() {
                    let _ = done.send(());
                }
            }
        }

        let budget = tight_budget(16, 1);
        let lease = budget.acquire(16).await.unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        // Dropping the sender opens the worker gate on every failure path.
        let gate = gate_tx;
        let caller = tokio::spawn(super::with_lease_on_worker(
            lease,
            ObservedBuffer(vec![9; 16], Some(dropped_tx)),
            move |buffer: &ObservedBuffer| {
                let _ = started_tx.send(());
                assert!(matches!(
                    gate_rx.recv_timeout(Duration::from_secs(15)),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
                ));
                let length = buffer.0.len();
                let _ = finished_tx.send(length);
                length
            },
        ));
        tokio::time::timeout(Duration::from_secs(3), started_rx)
            .await
            .expect("worker starts")
            .expect("worker announces");
        caller.abort();
        assert!(
            tokio::time::timeout(Duration::from_secs(3), caller)
                .await
                .expect("caller stops")
                .unwrap_err()
                .is_cancelled()
        );
        assert_eq!(
            budget.available_bytes(),
            0,
            "worker still owns the lease after caller abort"
        );
        assert_eq!(budget.available_slots(), 0);
        drop(gate);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(8), finished_rx)
                .await
                .expect("worker reaches its normal return")
                .expect("worker passed the gate without panic"),
            16
        );
        tokio::time::timeout(Duration::from_secs(8), dropped_rx)
            .await
            .expect("worker buffer is released")
            .expect("drop observed");
        tokio::time::timeout(Duration::from_secs(3), async {
            while budget.available_bytes() != 16 || budget.available_slots() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("worker lease is released");
    }

    #[tokio::test]
    async fn worker_panic_is_a_join_error_and_releases_its_lease() {
        let budget = tight_budget(16, 1);
        let lease = budget.acquire(16).await.unwrap();
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            super::with_lease_on_worker(lease, vec![1u8; 16], |_: &Vec<u8>| -> () {
                panic!("fixture worker panic")
            }),
        )
        .await
        .expect("panicking worker ends");
        assert!(outcome.unwrap_err().is_panic());
        assert_eq!(budget.available_bytes(), 16);
        assert_eq!(budget.available_slots(), 1);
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
/// Deliberate RED state: `BudgetClass`, `DataPlaneLimits`,
/// `DataPlaneRefusal`, `BudgetLease` and the class methods
/// (`the_joint_budget`, `acquire_validation`, `acquire_maintenance`,
/// `acquire_download`, `acquire_multipart_bytes`, `try_multipart_session`,
/// `acquire_spool`, `the_deployment_ceiling`) do not exist yet
/// (E0432/E0599); this module fixes the verifiable contract of the JOINT
/// budget, not the delivery. The implementation lands in the next commit.
#[cfg(test)]
mod hsp403_joint_budget_tests {
    use super::*;

    /// Small deterministic joint limits: tiny class counters, zero wait
    /// (instant fail-closed), a finite `Retry-After`.
    fn the_joint_limits() -> DataPlaneLimits {
        DataPlaneLimits {
            profile: BudgetProfile::Balanced,
            max_concurrent_validations: 1,
            max_multipart_sessions: 1,
            max_multipart_bytes: 1024,
            max_maintenance_transfers: 1,
            max_maintenance_bytes: 512,
            max_concurrent_per_account: 2,
            max_spool_bytes: 4096,
            replicas: 3,
            per_replica_bytes: 0,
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
    /// can starve every interactive request (RED: maintenance that
    /// monopolizes the traffic).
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
        assert_eq!(
            budget.available_bytes(),
            2048 - 512,
            "only the sweep's share is assigned: the oversize need took nothing"
        );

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
    /// (RED: the validation CPU coupled to the upload turnstile).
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
        let validation = budget.acquire_validation(1024).await.expect("validation");
        assert_eq!(budget.available_bytes(), 0);

        // The download draws the same joint pool: saturated, finitely.
        let err = budget
            .acquire_download(512, Some("acme"))
            .await
            .expect_err("the joint pool is spent");
        assert_eq!(
            err,
            DataPlaneRefusal::PoolSaturated {
                retry_after_secs: 2
            }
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
    /// download waiter cancelled MID-WAIT (the wait is real: two seconds
    /// of window, held capacity, the waiter parked on the pool) leaves
    /// the pool whole, and a lease that already held permits keeps them
    /// until IT dies.
    #[tokio::test]
    async fn cancellation_leaks_no_permit_and_releases_nothing_early() {
        let budget = Arc::new(UploadBudget::the_joint_budget(
            UploadBudgetLimits {
                max_metadata_bytes: 1024,
                max_payload_bytes: 4096,
                max_in_flight_bytes: 1024,
                max_concurrent_uploads: 2,
                acquire_timeout: Duration::from_secs(2),
                retry_after_secs: 2,
            },
            the_joint_limits(),
        ));
        let held = budget
            .acquire_download(768, Some("acme"))
            .await
            .expect("held");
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
            DataPlaneRefusal::AccountSaturated {
                retry_after_secs: 2
            }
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
            DataPlaneRefusal::SpoolSaturated {
                retry_after_secs: 2
            }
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
            UploadBudgetRefusal::Saturated {
                retry_after_secs: 2
            }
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
        CatalogSearch, CatalogWriter, DigestScope, MutableTag, PackageCoordinates, PackageVersion,
        Precondition, Publication, PublishOutcome, ReferrerRecord, RepositoryConfig,
        RepositoryDescriptor, RepositoryFormat, RepositoryMode, SearchPage, SearchQuery,
        TrustState,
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
    impl CatalogSearch for InMemoryCatalog {
        async fn repositories(
            &self,
            principal_account: &str,
        ) -> Result<Vec<RepositoryDescriptor>, CatalogError> {
            let state = self.state.lock().unwrap();
            let mut found: Vec<RepositoryDescriptor> = state
                .repos
                .values()
                .filter(|repository| repository.account == principal_account)
                .cloned()
                .collect();
            found.sort_by(|one, other| one.repo_key.cmp(&other.repo_key));
            Ok(found)
        }

        async fn search(
            &self,
            _principal_account: &str,
            _repositories: &[RepositoryDescriptor],
            _query: &SearchQuery,
        ) -> Result<SearchPage, CatalogError> {
            Err(CatalogError::unavailable(
                "the in-memory catalog does not search",
            ))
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
        /// The private spool the strict read spools into, alive as long
        /// as the harness.
        pub(crate) _spool: TempDir,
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
            // The private spool of the strict read (HSP-405): the
            // production composition roots mount one, so every fixture is
            // seam-ready the same way. A fixture that needs another place
            // overrides it in `wiring`.
            let spool = tempfile::tempdir().expect("spool dir");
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
                .with_catalog_search(catalog.clone())
                .with_content_store(store.clone())
                .with_body_limit(max_body)
                .with_upload_budget(UploadBudget::new(budget_limits))
                .with_verified_spool_dir(spool.path().to_path_buf())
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
                _spool: spool,
            }
        }
    }
}

/// The injection of the joint budget into the S3 write sessions (HSP-403),
/// the same pattern the capability matrix uses: the deployment injects the
/// implementation, the store never builds one. The adapter speaks the
/// store's sync seam and the joint budget's multipart class answers: the
/// session slot of the sessions class, and the bytes of the parts pending
/// and of the one being built under the class's share.
#[derive(Debug, Clone)]
pub struct MultipartBudgetAdapter {
    budget: UploadBudget,
}

impl MultipartBudgetAdapter {
    /// The adapter over a (joint or standalone) budget.
    pub fn new(budget: UploadBudget) -> Self {
        Self { budget }
    }
}

/// The lease wearing the sessions-class guard hat: held for its RAII.
#[allow(dead_code)]
struct LeaseSessionGuard(BudgetLease);
impl hodei_hub_s3::SessionGuard for LeaseSessionGuard {}

/// The lease wearing the bytes-guard hat: held for its RAII.
#[allow(dead_code)]
struct LeaseBytesGuard(BudgetLease);
impl hodei_hub_s3::BytesGuard for LeaseBytesGuard {}

impl hodei_hub_s3::TransferBudget for MultipartBudgetAdapter {
    fn try_open_session(&self) -> Option<Box<dyn hodei_hub_s3::SessionGuard>> {
        self.budget
            .try_multipart_session()
            .ok()
            .map(|lease| Box::new(LeaseSessionGuard(lease)) as Box<dyn hodei_hub_s3::SessionGuard>)
    }

    fn try_reserve_bytes(&self, bytes: usize) -> Option<Box<dyn hodei_hub_s3::BytesGuard>> {
        self.budget
            .try_multipart_bytes(bytes)
            .map(|lease| Box::new(LeaseBytesGuard(lease)) as Box<dyn hodei_hub_s3::BytesGuard>)
    }
}

/// The budget pulse tests (HSP-415, LST-12).
///
/// The battery holds the budget's EXPOSURE contract: measured
/// availability next to declared bounds, the declared unlimited shown
/// as such, and a saturation named ONLY from measured availability.
/// The RED probe of this contract was the previous commit; this one
/// holds the delivered exposure to its word.
#[cfg(test)]
mod hsp415_budget_pulse_tests {
    use super::*;

    /// A small deterministic joint budget: a pool of 1024 bytes, two
    /// upload slots, and a spool DECLARED unlimited (`0`).
    fn a_joint_budget() -> UploadBudget {
        UploadBudget::the_joint_budget(
            UploadBudgetLimits {
                max_metadata_bytes: 1024,
                max_payload_bytes: 4096,
                max_in_flight_bytes: 1024,
                max_concurrent_uploads: 2,
                acquire_timeout: Duration::ZERO,
                retry_after_secs: 1,
            },
            DataPlaneLimits {
                profile: BudgetProfile::Lean,
                max_concurrent_validations: 1,
                max_multipart_sessions: 2,
                max_multipart_bytes: 1024,
                max_maintenance_transfers: 1,
                max_maintenance_bytes: 256,
                max_concurrent_per_account: 0,
                max_spool_bytes: 0,
                replicas: 2,
                per_replica_bytes: 1024,
            },
        )
    }

    /// The pulse names the MEASURED availability of the pool and the
    /// classes next to the DECLARED bounds they live under; the
    /// declared unlimited spool shows as such, not as a zero.
    #[test]
    fn the_pulse_names_measured_availability_next_to_declared_bounds() {
        let budget = a_joint_budget();
        let pulse = budget.the_budget_pulse();
        assert!(pulse.joint);
        assert_eq!(pulse.profile, Some("lean"));
        assert_eq!(pulse.per_replica_bytes, Some(1024));
        assert_eq!(pulse.replicas, Some(2));
        assert_eq!(pulse.deployment_ceiling_bytes, Some(2048));
        assert_eq!(pulse.available_pool_bytes, 1024);
        assert_eq!(pulse.available_upload_slots, 2);
        assert_eq!(pulse.available_validation_slots, Some(1));
        assert_eq!(pulse.available_multipart_sessions, Some(2));
        assert_eq!(pulse.available_multipart_bytes, Some(1024));
        assert_eq!(pulse.available_maintenance_transfers, Some(1));
        assert_eq!(pulse.available_maintenance_bytes, Some(256));
        let spool = pulse.spool.expect("el pulso conjunto lleva el spool");
        assert_eq!(spool.declared_limit_bytes, 0);
        assert_eq!(
            spool.available_bytes, None,
            "lo declarado ilimitado no tiene permiso que leer: se muestra como tal"
        );
    }

    /// The measured availability MOVES with the permits taken and
    /// returns when the lease dies: the pulse is a fact of the instant,
    /// never a cached estimate.
    #[test]
    fn the_measured_availability_moves_with_the_permits_taken() {
        let budget = a_joint_budget();
        let lease = budget
            .try_multipart_bytes(512)
            .expect("media pool cabe en la clase");
        let pulse = budget.the_budget_pulse();
        assert_eq!(pulse.available_pool_bytes, 512);
        assert_eq!(pulse.available_multipart_bytes, Some(512));
        drop(lease);
        let pulse = budget.the_budget_pulse();
        assert_eq!(pulse.available_pool_bytes, 1024);
        assert_eq!(pulse.available_multipart_bytes, Some(1024));
    }

    /// The saturation is named ONLY from the measured availability: a
    /// quiet pool names nothing, a drained pool names its classes.
    #[test]
    fn the_saturation_shows_only_from_measured_availability() {
        let budget = a_joint_budget();
        assert!(
            budget.the_budget_pulse().the_saturation().is_empty(),
            "una pool en calma no nombra saturacion"
        );
        let _first = budget
            .try_multipart_bytes(512)
            .expect("la primera mitad entra");
        let _second = budget
            .try_multipart_bytes(512)
            .expect("la segunda mitad agota la pool");
        let notes = budget.the_budget_pulse().the_saturation();
        assert!(
            notes.contains(&SaturationNote::Pool),
            "la pool medida a cero se nombra: {notes:?}"
        );
        assert!(
            notes.contains(&SaturationNote::MultipartBytes),
            "la clase multipart medida a cero se nombra: {notes:?}"
        );
    }

    /// A standalone budget declares what it does not bound: no profile,
    /// no spool, and the plain pool it has always bounded.
    #[test]
    fn a_standalone_budget_declares_what_it_does_not_bound() {
        let budget = UploadBudget::for_body_limit(4096);
        let pulse = budget.the_budget_pulse();
        assert!(!pulse.joint);
        assert_eq!(pulse.profile, None, "sin plano conjunto no hay perfil");
        assert_eq!(pulse.per_replica_bytes, None);
        assert_eq!(
            pulse.spool, None,
            "el presupuesto aislato no acota el staging disk y lo declara"
        );
        assert_eq!(pulse.available_pool_bytes, DEFAULT_MAX_IN_FLIGHT_BYTES);
        assert_eq!(pulse.available_upload_slots, DEFAULT_MAX_CONCURRENT_UPLOADS);
        assert!(pulse.the_saturation().is_empty());
    }

    /// The saturation vocabulary is closed: every note the pulse can
    /// name is in the declared list, without duplicates.
    #[test]
    fn the_saturation_vocabulary_is_closed() {
        let notes = [
            SaturationNote::UploadSlots,
            SaturationNote::Pool,
            SaturationNote::ValidationSlots,
            SaturationNote::MultipartSessions,
            SaturationNote::MultipartBytes,
            SaturationNote::MaintenanceTransfers,
            SaturationNote::MaintenanceBytes,
            SaturationNote::Spool,
        ];
        assert_eq!(notes.len(), THE_SATURATION_NOTES.len());
        for note in notes {
            assert!(
                THE_SATURATION_NOTES.contains(&note.as_str()),
                "la nota `{}` no esta en el vocabulario declarado",
                note.as_str()
            );
        }
        let mut seen = THE_SATURATION_NOTES.to_vec();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), THE_SATURATION_NOTES.len());
    }
}

/// The serving admission of the verified spool (the gate adapter):
/// the spool lease names DISK only, and the RAM is reserved per
/// allocation through `acquire_buffer` -- the verification transport
/// chunk and every serving frame, each for exactly its bytes. The
/// spool ceiling's own arithmetic is not touched here.
#[cfg(test)]
mod hsp423_serving_admission {
    use super::*;
    use std::time::Duration;

    /// A small deterministic joint budget: the pool holds a handful of
    /// streaming chunks, the spool ceiling comfortably holds the asks,
    /// and the wait is zero so a saturation refuses at once.
    fn a_joint_budget(pool_chunks: usize, spool_bytes: usize) -> UploadBudget {
        let chunk = hodei_hub::blob::READ_CHUNK_BYTES;
        UploadBudget::the_joint_budget(
            UploadBudgetLimits {
                max_metadata_bytes: 1024 * 1024,
                max_payload_bytes: 64 * 1024 * 1024,
                max_in_flight_bytes: chunk * pool_chunks,
                max_concurrent_uploads: 4,
                acquire_timeout: Duration::ZERO,
                retry_after_secs: 2,
            },
            DataPlaneLimits {
                profile: BudgetProfile::Balanced,
                max_concurrent_validations: 1,
                max_multipart_sessions: 1,
                max_multipart_bytes: 1024 * 1024,
                max_maintenance_transfers: 1,
                max_maintenance_bytes: 1024 * 1024,
                max_concurrent_per_account: 0,
                max_spool_bytes: spool_bytes,
                replicas: 1,
                per_replica_bytes: chunk * pool_chunks,
            },
        )
    }

    /// A spool lease names disk only: with the whole RAM pool out on a
    /// live lease, the disk admission still succeeds and takes nothing
    /// from the pool; the RAM refusal lands where the RAM is asked
    /// for -- the per-allocation buffer reservation.
    #[tokio::test]
    async fn a_spool_lease_with_a_taken_pool_takes_disk_only() {
        let chunk = hodei_hub::blob::READ_CHUNK_BYTES;
        let budget = a_joint_budget(2, 8 * 1024 * 1024);
        let held = budget
            .acquire_download(chunk * 2, None)
            .await
            .expect("the whole pool is held");

        use hodei_hub::verified_read::{SpoolRefusal, VerifiedReadGate};
        let gate: &dyn VerifiedReadGate = &budget;
        let lease = gate
            .acquire_spool(2 * 1024 * 1024)
            .await
            .expect("the disk admission does not need the RAM pool");
        assert_eq!(
            budget.the_budget_pulse().available_pool_bytes,
            0,
            "the spool lease took nothing from the pool -- only the \
             held download lease is out"
        );
        // The disk gate itself saturates in its own arithmetic: two
        // permits are out, seven more do not fit the 8 MiB ceiling.
        let answer = gate.acquire_spool(7 * 1024 * 1024).await;
        match answer {
            Err(SpoolRefusal::Saturated { retry_after_secs }) => {
                assert_eq!(retry_after_secs, Some(2), "the refusal keeps the hint");
            }
            other => panic!("a disk ask past the held room is a saturation: {other:?}"),
        }
        // And a RAM ask with the pool taken is the saturation where
        // the frame will ask for it.
        let answer = gate.acquire_buffer(chunk as u64).await;
        assert!(
            matches!(
                answer,
                Err(SpoolRefusal::Saturated {
                    retry_after_secs: Some(2)
                })
            ),
            "the frame reservation saturates explicitly: {answer:?}"
        );
        drop(lease);
        drop(held);
        assert_eq!(
            budget.the_budget_pulse().available_pool_bytes,
            chunk * 2,
            "every permit came back"
        );
    }

    /// A refused spool admission holds nothing at all: the ask past
    /// the whole disk ceiling is the explicit negative, and the pool
    /// is exactly as it was.
    #[tokio::test]
    async fn a_refused_spool_admission_takes_no_pool() {
        let budget = a_joint_budget(2, 1024 * 1024);
        use hodei_hub::verified_read::{SpoolRefusal, VerifiedReadGate};
        let gate: &dyn VerifiedReadGate = &budget;
        let answer = gate.acquire_spool(4 * 1024 * 1024).await;
        assert!(
            matches!(answer, Err(SpoolRefusal::Exceeds)),
            "the ceiling's own negative is Exceeds: {answer:?}"
        );
        assert_eq!(
            budget.the_budget_pulse().available_pool_bytes,
            hodei_hub::blob::READ_CHUNK_BYTES * 2,
            "the refused admission holds nothing from the pool"
        );
    }

    /// While verified content lives, its spool lease holds the disk
    /// permits and no pool permit; each serving allocation's buffer
    /// lease holds exactly its bytes from the pool, and returns them
    /// when it dies.
    #[tokio::test]
    async fn a_served_spool_lease_holds_disk_and_frames_hold_their_bytes() {
        let chunk = hodei_hub::blob::READ_CHUNK_BYTES;
        let budget = a_joint_budget(4, 8 * 1024 * 1024);
        use hodei_hub::verified_read::VerifiedReadGate;
        let gate: &dyn VerifiedReadGate = &budget;
        let lease = gate
            .acquire_spool(2 * 1024 * 1024)
            .await
            .expect("the serving is admitted");
        assert_eq!(
            budget.the_budget_pulse().available_pool_bytes,
            chunk * 4,
            "the spool lease took no pool permit"
        );
        // Two retained frames: two buffer leases, counted in bytes.
        let frame_one = gate
            .acquire_buffer(chunk as u64)
            .await
            .expect("the first frame reservation");
        let frame_two = gate
            .acquire_buffer(chunk as u64)
            .await
            .expect("the second frame reservation");
        assert_eq!(
            budget.the_budget_pulse().available_pool_bytes,
            chunk * 2,
            "each retained frame holds exactly its own bytes"
        );
        drop(frame_one);
        assert_eq!(
            budget.the_budget_pulse().available_pool_bytes,
            chunk * 3,
            "a dead frame returns its bytes"
        );
        drop(frame_two);
        drop(lease);
        assert_eq!(
            budget.the_budget_pulse().available_pool_bytes,
            chunk * 4,
            "everything came back when the last owner died"
        );
    }

    /// HSP-506 (c): a buffer reservation names bytes only. With every
    /// upload slot taken and RAM free, a download frame still reserves
    /// its bytes; the slot count is untouched either way.
    #[tokio::test]
    async fn a_buffer_reservation_never_takes_an_upload_slot() {
        let budget = UploadBudget::new(UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 1024 * 1024,
            max_in_flight_bytes: 1024 * 1024,
            max_concurrent_uploads: 1,
            acquire_timeout: Duration::ZERO,
            retry_after_secs: 2,
        });
        let upload = budget.acquire(1024).await.expect("the one upload slot");
        assert_eq!(budget.available_slots(), 0);
        use hodei_hub::verified_read::VerifiedReadGate;
        let frame = budget
            .acquire_buffer(4096)
            .await
            .expect("a download frame with RAM free needs no upload slot");
        assert_eq!(
            budget.available_slots(),
            0,
            "the buffer reservation took no upload slot"
        );
        assert_eq!(
            budget.available_bytes(),
            1024 * 1024 - 1024 - 4096,
            "the frame holds exactly its bytes"
        );
        let download = budget
            .acquire_download(2048, None)
            .await
            .expect("a download with RAM free needs no upload slot");
        assert_eq!(
            budget.available_bytes(),
            1024 * 1024 - 1024 - 4096 - 2048,
            "the download holds exactly its bytes"
        );
        drop(frame);
        drop(download);
        assert_eq!(budget.available_bytes(), 1024 * 1024 - 1024);
        drop(upload);
        assert_eq!(budget.available_slots(), 1, "every slot came back");
    }
}
