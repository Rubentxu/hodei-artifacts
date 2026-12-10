//! The content store on top of an Object Store that speaks S3.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use aws_sdk_s3::Client;
use aws_sdk_s3::error::ProvideErrorMetadata;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
use bytes::Bytes;
use hodei_evidence::{ContentDigest, DigestAlgorithm};
use hodei_hub::blob::{
    BlobError, BlobReadSession, BlobStore, BlobWriteSession, CommitExpectation, ReadPolicy,
    ReadRequest, ReadSessionInfo, WriteHashLedger, is_a_sidecar_name,
};
use sha2::{Digest, Sha256};

use crate::budget::{BytesGuard, SessionGuard, TransferBudget};
use crate::capabilities::{S3BackendProfile, S3Capabilities};
use crate::observability::{
    PublicationSettlements, ReadRouteCounters, ReadRouteSnapshot, StagingCleanupSnapshot,
    WriteRouteCounters, WriteRouteLimits, WriteRouteSnapshot,
};
use crate::policy::{S3Policy, TheAvailability, TheCondition};
use crate::publication::{
    TheOccupant, TheRefusal, TheWrite, WinnerVerdict, is_precondition_failed, the_refusal_of,
};
use crate::read::{S3BlobReadSession, the_content_range_of};

/// The prefix under which content lives inside the bucket.
pub(crate) const BLOB_PREFIX: &str = "blobs";

/// The prefix under which staging lives: in-progress multipart uploads and
/// the leftovers that a failure left between the complete and the copy.
pub(crate) const STAGING_PREFIX: &str = "staging";

/// The key under which the store stamps the object's digest. The ETag
/// is no use (in a multipart it is not the body's sha256), and a publication
/// that cannot be told apart from a foreign leftover forces a re-read to deduplicate.
/// The stamp is an aid to avoid rewriting what is already right; what
/// rules, when a serious decision must be made, are the bytes.
pub(crate) const DIGEST_METADATA: &str = "hodei-sha256";

/// How far it is worth reading a pre-existing object WHOLE to check
/// whether it is the content: above this, reading it whole costs more
/// than the copy being avoided, and it is streamed instead -- or
/// repaired by writing.
pub(crate) const MAX_WHOLE_VERIFY: u64 = 64 * 1024 * 1024;

/// The default small-object threshold: content of up to one
/// mebibyte publishes with ONE conditional PUT to the CAS key, and no
/// multipart upload is ever created for it. Configurable per deployment
/// with `with_small_object_threshold`; always bounded by the budget
/// (`check` refuses a threshold above `part_size`, the reservation the
/// session already holds), so the small path can never grow outside the
/// memory the write sessions draw.
pub const SMALL_OBJECT_THRESHOLD: usize = 1024 * 1024;

/// What the store constructor declared wrongly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum S3BlobConfigError {
    /// The part size is below the minimum that S3 accepts
    /// for every part that is not the last: five megabytes.
    PartTooSmall { given: usize, minimum: usize },
    /// There cannot be zero simultaneous in-flight parts.
    NoInflightParts,
    /// The small-object threshold is above the part size: a small write
    /// would need a buffer the session's own reservation does not hold,
    /// and the small path would grow outside the budget. The
    /// threshold lives UNDER the part size, never above it.
    SmallThresholdAbovePartSize { given: usize, maximum: usize },
}

/// How this store behaves.
#[derive(Clone)]
pub struct S3BlobConfig {
    /// The bucket where the content lives.
    pub bucket: String,
    /// The part size of the multipart upload. In-flight memory
    /// per session is bounded by `part_size * max_inflight_parts`.
    pub part_size: usize,
    /// How many parts a session allows in flight before waiting.
    pub max_inflight_parts: usize,
    /// The backend family the endpoint belongs to: the key of the
    /// declared capability matrix. The default is [`S3BackendProfile::Unknown`]
    /// -- the conservative path for every operation nothing accredits.
    /// A deployment that declares its family enables the operations the
    /// declaration accredits. Ranged reads instead validate each response.
    pub profile: S3BackendProfile,
    /// The version the deployment declares the endpoint runs, as the
    /// configuration states it -- never probed: no write is ever spent
    /// to learn it. The capability declaration is anchored to the
    /// version its states were fixed against, and an accreditation only
    /// travels to a deployment whose declared version the anchor
    /// covers: a deployment that declares a version outside the anchor
    /// runs the conservative path, because the declaration speaks for
    /// its version and for no other. `None` inherits the anchor's
    /// assumption, and the boot names that inheritance.
    pub backend_version: Option<String>,
    /// The budget the write sessions draw their parts and their life
    /// from, injected by the deployment: one session slot per live
    /// staging stream, the bytes of the parts pending and of the one
    /// being built, and the bytes of every copy part. `None` keeps the
    /// store as it always was: the session bounds itself by waiting over
    /// `max_inflight_parts` and nothing else.
    pub budget: Option<std::sync::Arc<dyn TransferBudget>>,
    /// The small-object threshold, in bytes: content of up to
    /// this size is published with ONE conditional PUT to the CAS key,
    /// and no multipart upload is ever created for it -- an empty content
    /// included. It lives UNDER the budget: the small session's buffer is
    /// the same reservation every session holds (`part_size`), so the
    /// check refuses a threshold above `part_size`.
    pub small_object_threshold: usize,
    /// How long a part may take before the session stops its worker,
    /// joins it and gives the part up for lost. The default is
    /// [`UPLOAD_TIMEOUT`]; a shorter one is how the wait is injected
    /// where the store must be proven, and a shorter one changes no
    /// outcome except the wait itself: the expired wait stops the
    /// worker before the verdict either way.
    pub the_part_timeout: Duration,
}

impl S3BlobConfig {
    /// The configuration with the deployment's default values: the
    /// conservative profile, which sends no precondition it cannot
    /// prove.
    pub fn new(bucket: impl Into<String>) -> Self {
        Self {
            bucket: bucket.into(),
            part_size: 8 * 1024 * 1024,
            max_inflight_parts: 4,
            profile: S3BackendProfile::Unknown,
            backend_version: None,
            budget: None,
            small_object_threshold: SMALL_OBJECT_THRESHOLD,
            the_part_timeout: UPLOAD_TIMEOUT,
        }
    }

    /// The version the deployment declares the endpoint runs, or `None`
    /// when it asserts nothing and inherits the declaration's anchor.
    pub fn with_backend_version(mut self, version: Option<String>) -> Self {
        self.backend_version = version;
        self
    }

    /// The declared endpoint version, if the deployment declared one.
    pub fn the_backend_version(&self) -> Option<&str> {
        self.backend_version.as_deref()
    }

    /// The part size of the multipart upload, in bytes. Must respect the
    /// minimum S3 accepts for every part that is not the last; the
    /// constructor checks it.
    pub fn with_part_size(mut self, part_size: usize) -> Self {
        self.part_size = part_size;
        self
    }

    /// The small-object threshold, in bytes: content of up to
    /// this size is published with one conditional PUT and no multipart
    /// upload. The constructor refuses a threshold above the part size:
    /// the small path lives under the session's own buffer reservation,
    /// never outside the budget.
    pub fn with_small_object_threshold(mut self, threshold: usize) -> Self {
        self.small_object_threshold = threshold;
        self
    }

    /// How many parts one session allows in flight before waiting.
    pub fn with_max_inflight_parts(mut self, parts: usize) -> Self {
        self.max_inflight_parts = parts;
        self
    }

    /// The budget the write sessions draw from. Following the
    /// capabilities pattern: the deployment injects the implementation,
    /// the store never builds one.
    pub fn with_budget(mut self, budget: std::sync::Arc<dyn TransferBudget>) -> Self {
        self.budget = Some(budget);
        self
    }

    /// How long a part may take before the session stops its worker and
    /// gives the part up for lost. Whatever the value, the expired wait
    /// stops the worker before the verdict travels: the injection only
    /// decides when the wait ends.
    pub fn with_part_timeout(mut self, timeout: Duration) -> Self {
        self.the_part_timeout = timeout;
        self
    }

    /// The configuration naming the endpoint's family: what the declared
    /// matrix accredits is what the store sends.
    pub fn with_profile(mut self, profile: S3BackendProfile) -> Self {
        self.profile = profile;
        self
    }

    /// The memory ceiling per in-progress session, in bytes.
    pub fn the_memory_budget(&self) -> usize {
        self.part_size * self.max_inflight_parts
    }

    fn check(&self) -> Result<(), S3BlobConfigError> {
        const MINIMUM_PART: usize = 5 * 1024 * 1024;
        if self.part_size < MINIMUM_PART {
            return Err(S3BlobConfigError::PartTooSmall {
                given: self.part_size,
                minimum: MINIMUM_PART,
            });
        }
        if self.max_inflight_parts == 0 {
            return Err(S3BlobConfigError::NoInflightParts);
        }
        if self.small_object_threshold > self.part_size {
            return Err(S3BlobConfigError::SmallThresholdAbovePartSize {
                given: self.small_object_threshold,
                maximum: self.part_size,
            });
        }
        Ok(())
    }
}

/// The content store on an S3-compatible Object Store.
///
/// The client arrives built from outside, with the credential chain that
/// the deployment chose: the store sees no secrets and therefore cannot
/// leak them. `Debug` prints the public configuration and the bucket, never
/// the client. A clone is the same store: the client, the gate and the
/// route's counters are shared, only the handle differs.
#[derive(Clone)]
pub struct S3BlobStore {
    pub(crate) client: Client,
    pub(crate) config: S3BlobConfig,
    /// The policy of this store: the declared matrix of the configured
    /// profile, bound to the version the deployment declares it runs.
    /// Every route that must know what may be sent and what may be
    /// believed asks the policy; none of them reads the matrix.
    pub(crate) policy: S3Policy,
    /// The barrier between publishing a blob and collecting it, the same one
    /// guaranteed in-process by the file store.
    pub(crate) gate: Arc<tokio::sync::Mutex<()>>,
    /// The write route's counters: shared with every
    /// session the store opens, so the whole route's cost is one
    /// snapshot.
    pub(crate) counters: Arc<WriteRouteCounters>,
    /// The read route's counters: shared with every
    /// read session the store opens, so the whole route's cost is one
    /// snapshot.
    pub(crate) read_counters: Arc<ReadRouteCounters>,
}

impl std::fmt::Debug for S3BlobStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("S3BlobStore")
            .field("bucket", &self.config.bucket)
            .field("part_size", &self.config.part_size)
            .field("max_inflight_parts", &self.config.max_inflight_parts)
            .field("profile", &self.config.profile)
            .finish_non_exhaustive()
    }
}

impl S3BlobStore {
    /// The store over an already configured client.
    pub fn new(client: Client, config: S3BlobConfig) -> Result<Self, S3BlobConfigError> {
        config.check()?;
        // The policy is built once, here: the declared matrix of the
        // profile, bound to the version the deployment declares it runs.
        // The routes ask it; they never read the matrix themselves.
        let policy = S3Policy::new(
            S3Capabilities::for_profile(config.profile),
            config.the_backend_version().map(str::to_owned),
        );
        Ok(Self {
            client,
            config,
            policy,
            gate: Arc::new(tokio::sync::Mutex::new(())),
            counters: Arc::new(WriteRouteCounters::default()),
            read_counters: Arc::new(ReadRouteCounters::default()),
        })
    }

    /// The declared matrix this store runs on: the states, the source
    /// and the date of the declaration. Readiness and the boot report
    /// use it to say what the store limits itself on. It is a REPORT of
    /// the declaration, not a decision: the decisions belong to the
    /// store's policy.
    pub fn capabilities(&self) -> &S3Capabilities {
        self.policy.capabilities()
    }

    /// The instant of the publication settlements: the typed verdicts
    /// of every publication this store ran, and the refusal kinds that
    /// fed them.
    pub fn the_settlement_snapshot(&self) -> PublicationSettlements {
        self.counters.the_settlements()
    }

    /// The instant of the staging cleanups: the drops that happened and
    /// the drops that failed, counted apart from the publications they
    /// followed.
    pub fn the_staging_cleanup_snapshot(&self) -> StagingCleanupSnapshot {
        self.counters.the_staging_cleanup_snapshot()
    }

    /// The instant of the write route's counters: what
    /// every publication and every race has spent on the object store
    /// since the store was built.
    pub fn the_write_route_snapshot(&self) -> WriteRouteSnapshot {
        self.counters.the_snapshot()
    }

    /// The instant of the read route's counters: the
    /// GETs, HEADs and Range GETs every read spent, the bytes actually
    /// served, and the integrity verdicts the route raised.
    pub fn the_read_route_snapshot(&self) -> ReadRouteSnapshot {
        self.read_counters.the_snapshot()
    }

    /// The memory limits the route decision lives under: the small
    /// threshold, the part shape and the per-session ceiling.
    pub fn the_write_route_limits(&self) -> WriteRouteLimits {
        WriteRouteLimits {
            small_object_threshold: self.config.small_object_threshold,
            part_size: self.config.part_size,
            max_inflight_parts: self.config.max_inflight_parts,
            the_memory_per_session: self.config.the_memory_budget(),
        }
    }

    /// The key of a content item.
    pub fn the_key_of(&self, digest: &ContentDigest) -> String {
        blob_key(digest)
    }

    /// The digest that a key states, if the key belongs to a blob of this
    /// store. Anything else is neither listed nor deleted.
    pub(crate) fn digest_of_key(key: &str) -> Option<ContentDigest> {
        let name = key
            .strip_prefix(&format!("{BLOB_PREFIX}/"))?
            .rsplit('/')
            .next()?;
        let valid = name.len() == 64
            && name
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        if !valid {
            return None;
        }
        Some(ContentDigest::sha256(name))
    }

    /// The base64 MD5 of a part, the integrity condition that S3
    /// checks on the server before accepting the part as good.
    pub(crate) fn content_md5(chunk: &[u8]) -> String {
        use base64::Engine;
        use md5::Digest;
        base64::engine::general_purpose::STANDARD.encode(md5::Md5::digest(chunk).as_slice())
    }

    /// S3's last-modified, as age from now.
    pub(crate) fn age_of(last_modified: Option<&aws_smithy_types::DateTime>) -> Option<Duration> {
        let epoch = std::time::UNIX_EPOCH.elapsed().ok()?;
        let then = Duration::from_secs(last_modified?.secs().max(0) as u64);
        Some(epoch.saturating_sub(then))
    }

    /// The service error to deal with: what is missing is
    /// `NotFound`; everything else means the store was not available.
    /// The saturation of the injected budget: finite, named, and it
    /// answers BEFORE any byte is staged. `Unavailable` is the session's
    /// vocabulary for "this store cannot proceed", and the reason says
    /// the budget refused, not the backend.
    fn the_budget_saturated(operation: &str) -> BlobError {
        Self::unavailable(
            operation,
            "the multipart budget is saturated: the admission is refused              before any byte is staged",
        )
    }

    pub(crate) fn unavailable(operation: &str, detail: impl std::fmt::Display) -> BlobError {
        BlobError::Unavailable(format!("the object store failed to {operation}: {detail}"))
    }

    /// The raw header of a key, with `None` if it is not there. It is the HEAD
    /// that the no-overwrite decision needs, and it distinguishes "it is not
    /// there" from "I cannot look" (the latter is not disguised as the former).
    pub(crate) async fn head_key(
        &self,
        key: &str,
    ) -> Result<Option<aws_sdk_s3::operation::head_object::HeadObjectOutput>, BlobError> {
        match self
            .client
            .head_object()
            .bucket(&self.config.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(head) => Ok(Some(head)),
            Err(error) if is_not_found(&error) => Ok(None),
            Err(error) => Err(Self::unavailable("look up the content", error)),
        }
    }
}

/// Whether the service error says the content is not there.
pub(crate) fn is_not_found(error: &aws_sdk_s3::error::SdkError<impl ProvideErrorMetadata>) -> bool {
    matches!(
        ProvideErrorMetadata::code(error),
        Some("NoSuchKey") | Some("NotFound")
    )
}

/// Whether the key is an in-progress write of this store.
///
/// The pattern is set by `new_staging_key`: `staging/<pid>-<nanos:x>-<counter:x>`,
/// the same as the file store's without the `.part`. A key with another
/// shape under the staging prefix does not belong to this store: it is not listed,
/// not aborted and not counted (it could be another application's staging
/// sharing the bucket, and deleting what belongs to others is not part of the contract).
///
/// The discriminator is formal, not ownership-based: another application that
/// chose the same pattern by chance would see its old uploads
/// aborted. It is the same precondition as the digest stamp (the bucket is
/// this service's), and with pid and nanos a real tie requires an identical clock and
/// process number on two machines against the same bucket.
pub(crate) fn is_a_staging_key(key: &str) -> bool {
    let Some(stem) = key.strip_prefix(&format!("{STAGING_PREFIX}/")) else {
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

#[async_trait::async_trait]
impl BlobStore for S3BlobStore {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        let digest = ContentDigest::of_bytes(bytes);
        // In a CAS the key is the digest of the content being sent, so
        // publishing the same content twice is not an error and does not
        // store twice. What the conditional write adds over the plain
        // one is the guarantee that the object that was already there
        // **is** the content: the PUT only goes in if the key is free,
        // and whatever is not proven -- refused, landed without a
        // condition, answered by nobody -- is settled by the one
        // strategy the small publication runs: the occupant is looked
        // at, proven by its bytes where they answer, repaired where it
        // is proven foreign, never deduplicated by assumption.
        let body = Bytes::copy_from_slice(bytes);
        self.the_small_publication(&digest, body).await?;
        Ok(digest)
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        self.get_with(digest, ReadPolicy::Verify).await
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        match self.head(digest).await {
            Ok(_) => Ok(true),
            Err(BlobError::NotFound) => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        // The sessions class first: a saturated admission is
        // named and finite BEFORE any byte is staged -- the object store
        // is not even touched.
        let session_slot = match &self.config.budget {
            Some(budget) => match budget.try_open_session() {
                Some(slot) => Some(slot),
                None => return Err(Self::the_budget_saturated("open the staging session")),
            },
            None => None,
        };
        // The in-progress write is born LAZY: the multipart
        // upload materializes when the first part flies, never before. A
        // write that ends under the small threshold never creates one --
        // its commit publishes the buffer with ONE conditional PUT -- and
        // opening a session is a local decision that touches no object
        // store.
        let staging_key = new_staging_key();
        // The part BEING BUILT draws its bytes before a single byte of it
        // exists: the reservation covers the buffer up to `part_size`.
        let budget = self.config.budget.clone();
        let buffer_budget = match &budget {
            Some(budget) => match budget.try_reserve_bytes(self.config.part_size) {
                Some(guard) => Some(guard),
                None => return Err(Self::the_budget_saturated("reserve the part being built")),
            },
            None => None,
        };
        // The session's hasher is the single owner of this upload's
        // identity digest: its start is counted, once.
        self.counters.one_more_hasher();
        Ok(Box::new(S3BlobWriteSession {
            client: self.client.clone(),
            config: self.config.clone(),
            policy: self.policy.clone(),
            gate: Arc::clone(&self.gate),
            counters: Arc::clone(&self.counters),
            read_counters: Arc::clone(&self.read_counters),
            upload_key: staging_key,
            upload_id: None,
            route: WriteRoute::Staging,
            expected: None,
            budget,
            _session_slot: session_slot,
            buffer_budget,
            buffer: Vec::new(),
            pending: VecDeque::new(),
            completed: Vec::new(),
            part_number: 0,
            hasher: Sha256::new(),
            written: 0,
            open: true,
            durable: false,
            covers_all: true,
        }))
    }

    /// The write session of content whose digest is already known:
    /// the direct multipart route's gate.
    ///
    /// The route is decided WITH the store's policy, and the direct
    /// route demands ALL its preconditions: the expected digest travels
    /// here, BEFORE any session exists; the commit proves the complete
    /// hash before touching the final key; and the publication's atomic
    /// point is a `CompleteMultipartUpload` with `If-None-Match: *`,
    /// which only a profile that accredits the conditional complete may
    /// believe. Where any of that is missing -- an unknown or unsupported
    /// profile, a deployment that never declared its family -- the session
    /// is the staging one: same bytes, same commit, and the publication
    /// keeps its staging + copy. Direct is never guessed: accreditation
    /// or staging.
    async fn begin_declared(
        &self,
        expected: &ContentDigest,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        if !self.policy.the_conditional_complete().travels() {
            return self.begin().await;
        }
        // The sessions class first, then the buffer reservation:
        // the direct session draws exactly what a staging one does.
        let session_slot = match &self.config.budget {
            Some(budget) => match budget.try_open_session() {
                Some(slot) => Some(slot),
                None => return Err(Self::the_budget_saturated("open the direct session")),
            },
            None => None,
        };
        let budget = self.config.budget.clone();
        let buffer_budget = match &budget {
            Some(budget) => match budget.try_reserve_bytes(self.config.part_size) {
                Some(guard) => Some(guard),
                None => return Err(Self::the_budget_saturated("reserve the part being built")),
            },
            None => None,
        };
        // The upload, when it materializes, is created DIRECTLY on the
        // CAS key the digest names -- still lazily: a declared write that
        // ends under the small threshold publishes with one conditional
        // PUT and never creates a multipart at all. The create carries
        // the digest stamp, because the complete publishes in place and
        // there is no later copy to stamp the object.
        // The session's hasher is the single owner of this upload's
        // identity digest: its start is counted, once.
        self.counters.one_more_hasher();
        Ok(Box::new(S3BlobWriteSession {
            client: self.client.clone(),
            config: self.config.clone(),
            policy: self.policy.clone(),
            gate: Arc::clone(&self.gate),
            counters: Arc::clone(&self.counters),
            read_counters: Arc::clone(&self.read_counters),
            upload_key: blob_key(expected),
            upload_id: None,
            route: WriteRoute::Direct,
            expected: Some(expected.clone()),
            budget,
            _session_slot: session_slot,
            buffer_budget,
            buffer: Vec::new(),
            pending: VecDeque::new(),
            completed: Vec::new(),
            part_number: 0,
            hasher: Sha256::new(),
            written: 0,
            open: true,
            durable: false,
            covers_all: true,
        }))
    }

    /// Reopen an in-progress multipart upload from the journal's
    /// handle: `staging/<pid>-<nanos>-<counter>` and its `upload_id`.
    ///
    /// The store is the authority on what is there: the parts are listed and
    /// the **prefix** is taken (ordered by number) whose sum is
    /// exactly the offset that the journal declares. A multipart with
    /// more bytes than declared is not an error as long as that prefix
    /// exists: the parts that the authority did not record are those of a
    /// process that died between the upload and the advance, they stay out of
    /// the complete's list and are never published; the bucket's lifecycle
    /// collects them. If no prefix sums to what was declared (overlapping
    /// bytes from two writers), the resume fails and the upload is
    /// redone: publishing ahead of the authority is forbidden.
    async fn resume(
        &self,
        handle: &str,
        written: u64,
    ) -> Result<Box<dyn hodei_hub::blob::BlobWriteSession>, BlobError> {
        // The resume lives off `ListParts` and the prefix semantics: a
        // backend whose profile does not accredit them cannot hold half
        // of an upload's truth, and half a truth is worse than no
        // resume -- the upload is redone instead.
        if let TheAvailability::Unavailable { reason } = self.policy.the_multipart_resume() {
            return Err(BlobError::Unavailable(format!(
                "{reason}; the upload is redone"
            )));
        }
        let (key, upload_id) = handle.split_once('\u{0}').ok_or_else(|| {
            BlobError::Unavailable("the session handle is not a multipart".to_owned())
        })?;
        // The route the handle names: a staging key is the
        // classic resume; a BLOB key names a direct upload, which only a
        // profile that accredits the conditional complete may have
        // created, and whose resume carries one more verdict -- if the
        // destination is already published, the race settled without this
        // replica: the resume refuses, the sweep aborts the stale upload
        // and the journal reconciles against the published content.
        // The reopened session CARRIES the digest its key names: the
        // direct route's key IS the digest, so the resumed
        // session knows its expected digest exactly as a fresh
        // `begin_declared` one does -- and the commit's guard (the
        // expectation of open versus the expectation of commit) stays
        // strict and meaningful for it too.
        let (route, opened_for) = if is_a_staging_key(key) {
            (WriteRoute::Staging, None)
        } else {
            let Some(digest) = Self::digest_of_key(key) else {
                return Err(BlobError::Unavailable(
                    "the session handle is not a staging upload of this store".to_owned(),
                ));
            };
            if let TheCondition::Unconditioned { reason } = self.policy.the_conditional_complete() {
                return Err(BlobError::Unavailable(format!(
                    "{reason}; a direct upload on the blob key cannot be resumed \
                     because this store never creates one"
                )));
            }
            if self.exists(&digest).await.unwrap_or(true) {
                return Err(BlobError::Unavailable(
                    "the direct upload's key is already published: the resume refuses, \
                     the sweep aborts the stale upload and the journal reconciles"
                        .to_owned(),
                ));
            }
            (WriteRoute::Direct, Some(digest))
        };
        let mut listed: Vec<(i32, u64, String)> = Vec::new();
        let mut marker: Option<String> = None;
        loop {
            let mut request = self
                .client
                .list_parts()
                .bucket(&self.config.bucket)
                .key(key)
                .upload_id(upload_id)
                .max_parts(1000);
            if let Some(marker) = &marker {
                request = request.part_number_marker(marker.clone());
            }
            let page = match request.send().await {
                Ok(page) => page,
                Err(error) if is_not_found(&error) => {
                    return Err(BlobError::Unavailable(
                        "the staging upload does not exist".to_owned(),
                    ));
                }
                Err(error) => {
                    return Err(Self::unavailable("list the parts of the session", error));
                }
            };
            for part in page.parts() {
                let number = part.part_number().unwrap_or(0);
                let size = part.size().unwrap_or(0) as u64;
                let e_tag = part.e_tag().unwrap_or_default().to_owned();
                listed.push((number, size, e_tag));
            }
            if page.is_truncated() != Some(true) {
                break;
            }
            marker = page.next_part_number_marker.map(|value| value.to_string());
            if marker.is_none() {
                break;
            }
        }
        listed.sort_by_key(|(number, _size, _tag)| *number);
        let mut parts: Vec<CompletedPart> = Vec::new();
        let mut highest = 0i32;
        let mut total = 0u64;
        for (number, size, e_tag) in &listed {
            if total + size > written {
                break;
            }
            total += size;
            highest = *number;
            parts.push(
                CompletedPart::builder()
                    .part_number(*number)
                    .e_tag(e_tag)
                    .build(),
            );
        }
        if total != written {
            return Err(BlobError::Unavailable(format!(
                "the staging upload does not hold a prefix of exactly {written} bytes and the journal declared {written}"
            )));
        }
        // The sessions class first, then the part being built:
        // the reopened session draws the same budget a fresh one does.
        let session_slot = match &self.config.budget {
            Some(budget) => match budget.try_open_session() {
                Some(slot) => Some(slot),
                None => return Err(Self::the_budget_saturated("reopen the staging session")),
            },
            None => None,
        };
        let budget = self.config.budget.clone();
        let buffer_budget = match &budget {
            Some(budget) => match budget.try_reserve_bytes(self.config.part_size) {
                Some(guard) => Some(guard),
                None => return Err(Self::the_budget_saturated("reserve the part being built")),
            },
            None => None,
        };
        // The resumed session's PARTIAL hasher is a deliberate start too:
        // counted, and the commit will not trust it for
        // identity -- the cold publication verifies by stream.
        self.counters.one_more_hasher();
        Ok(Box::new(S3BlobWriteSession {
            client: self.client.clone(),
            config: self.config.clone(),
            policy: self.policy.clone(),
            gate: Arc::clone(&self.gate),
            counters: Arc::clone(&self.counters),
            read_counters: Arc::clone(&self.read_counters),
            upload_key: key.to_owned(),
            upload_id: Some(upload_id.to_owned()),
            route,
            expected: opened_for,
            budget,
            _session_slot: session_slot,
            buffer_budget,
            buffer: Vec::new(),
            pending: VecDeque::new(),
            completed: parts,
            part_number: highest,
            hasher: Sha256::new(),
            written,
            open: true,
            // The journal is the staging authority; the local hasher did not
            // see the parts that were already there.
            durable: true,
            covers_all: written == 0,
        }))
    }

    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        let bytes = self.read(digest, None).await?;
        if policy == ReadPolicy::Verify {
            let found = ContentDigest::of_bytes(&bytes);
            if found != *digest {
                // The digest lie is the read route's observable
                // integrity failure.
                self.read_counters.the_integrity_failure();
                return Err(BlobError::Corrupted {
                    expected: digest.clone(),
                    found,
                });
            }
        }
        Ok(bytes)
    }

    async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
        let head = self.head(digest).await?;
        Ok(head.unwrap_or(0))
    }

    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        let mut session = self
            .open_read(digest, ReadRequest::the_range(offset, length))
            .await?;
        let mut bytes = Vec::new();
        while let Some(chunk) = session.next_chunk().await? {
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    /// The native read session of the object store: **one** continuous GET
    /// of the whole object, or **one** Range GET for an interval, and the
    /// transport's own body consumed in parts. No HEAD precedes
    /// it: the verdicts are taken from the response headers of the same
    /// GET, before the first byte is served. The only exception is the
    /// empty interval, for which the GET is not necessary: one HEAD, the
    /// only one the session may spend, settles existence and total.
    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        match request.range {
            None => {
                // The whole content: the response's content-length is the
                // total, and the expected length is settled against it
                // before the first byte.
                let got = self.get_the_object(digest, None, None).await?;
                let total = got
                    .content_length
                    .map(|length| length.max(0) as u64)
                    .ok_or_else(|| {
                        Self::unavailable(
                            "read the content",
                            "the object store served no content-length",
                        )
                    })?;
                if let Some(expected) = request.expected_length
                    && expected != total
                {
                    self.read_counters.the_integrity_failure();
                    return Err(BlobError::LengthMismatch {
                        expected,
                        found: total,
                    });
                }
                Ok(Box::new(S3BlobReadSession::new(
                    ReadSessionInfo {
                        digest: digest.clone(),
                        total_length: total,
                        offset: 0,
                        length: total,
                    },
                    Some(got.body),
                    None,
                    Arc::clone(&self.read_counters),
                )))
            }
            Some(the_range) if the_range.length == 0 => {
                // An empty interval: the GET would be a protocol oddity for
                // nothing. One HEAD settles existence, total and the offset
                // bound, and the session is born exhausted.
                let total = self.head(digest).await?.ok_or_else(|| {
                    Self::unavailable(
                        "look up the content",
                        "the object store served no content-length",
                    )
                })?;
                if let Some(expected) = request.expected_length
                    && expected != total
                {
                    self.read_counters.the_integrity_failure();
                    return Err(BlobError::LengthMismatch {
                        expected,
                        found: total,
                    });
                }
                if the_range.offset > total {
                    self.read_counters.the_integrity_failure();
                    return Err(BlobError::LengthMismatch {
                        expected: the_range.length,
                        found: total.saturating_sub(the_range.offset),
                    });
                }
                Ok(Box::new(S3BlobReadSession::new(
                    ReadSessionInfo {
                        digest: digest.clone(),
                        total_length: total,
                        offset: the_range.offset,
                        length: 0,
                    },
                    None,
                    None,
                    Arc::clone(&self.read_counters),
                )))
            }
            Some(the_range) => {
                // The response must establish this interval on every request,
                // regardless of the backend's advertised capability or version.
                // This checks transport metadata, not the content digest.
                let asked_end = the_range.offset.checked_add(the_range.length - 1).ok_or(
                    BlobError::LengthMismatch {
                        expected: the_range.length,
                        found: 0,
                    },
                )?;
                let asked = format!("bytes={}-{}", the_range.offset, asked_end);
                let got = self
                    .get_the_object(digest, Some(&asked), Some(the_range.length))
                    .await?;
                let (served_start, served_end, total) = got
                    .content_range
                    .as_deref()
                    .and_then(the_content_range_of)
                    .ok_or_else(|| {
                        // A ranged read without a content-range is a response
                        // that does not declare its range: it cannot be told
                        // apart from the whole object, and it is not served.
                        Self::unavailable(
                            "read the range",
                            format!(
                                "the object store served no content-range for the asked {asked}"
                            ),
                        )
                    })?;
                if served_start != the_range.offset {
                    return Err(Self::unavailable(
                        "read the range",
                        format!(
                            "the object store served the range {served_start}-{served_end} for the asked {asked}"
                        ),
                    ));
                }
                // The range that goes past the end: the verdict
                // `read_range` gives, the same numbers.
                let available = total.saturating_sub(served_start);
                if the_range.length > available {
                    self.read_counters.the_integrity_failure();
                    return Err(BlobError::LengthMismatch {
                        expected: the_range.length,
                        found: available,
                    });
                }
                if served_end != asked_end {
                    return Err(Self::unavailable(
                        "read the range",
                        format!(
                            "the object store served the range {served_start}-{served_end} for the asked {asked}"
                        ),
                    ));
                }
                if let Some(length) = got.content_length
                    && (length < 0 || length as u64 != the_range.length)
                {
                    self.read_counters.the_integrity_failure();
                    return Err(BlobError::LengthMismatch {
                        expected: the_range.length,
                        found: length.max(0) as u64,
                    });
                }
                // The expected length is settled against the total the
                // content-range declares, still before the first byte.
                if let Some(expected) = request.expected_length
                    && expected != total
                {
                    self.read_counters.the_integrity_failure();
                    return Err(BlobError::LengthMismatch {
                        expected,
                        found: total,
                    });
                }
                Ok(Box::new(S3BlobReadSession::new(
                    ReadSessionInfo {
                        digest: digest.clone(),
                        total_length: total,
                        offset: the_range.offset,
                        length: the_range.length,
                    },
                    Some(got.body),
                    // Use the client's configured grace when present. An
                    // unconfigured or disabled client still needs a finite
                    // range budget; the SDK builder supplies its default.
                    Some(
                        self.client
                            .config()
                            .stalled_stream_protection()
                            .map(|config| config.grace_period())
                            .unwrap_or_else(|| {
                                aws_sdk_s3::config::StalledStreamProtectionConfig::enabled()
                                    .build()
                                    .grace_period()
                            }),
                    ),
                    Arc::clone(&self.read_counters),
                )))
            }
        }
    }

    /// Checks the content against its digest **by its bytes**, in one
    /// streamed pass: the GET's own body is consumed chunk by chunk,
    /// the SHA-256 is computed inside that pass and the length is
    /// settled against the content-length the response declared. The
    /// object is never brought whole into the process: what the caller
    /// gets is the verdict, not the content.
    ///
    /// The verdict is the store's own vocabulary: a content that is not
    /// there is `NotFound`, a body whose length lied is a
    /// `LengthMismatch`, and a body whose bytes do not hash to the
    /// declared digest is a `Corrupted` with both digests named.
    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.verify_the_content_by_stream(digest).await
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    fn reclaimer(&self) -> Option<&dyn hodei_hub::reclaim::BlobReclaim> {
        Some(self)
    }

    fn conditional(&self) -> Option<&dyn hodei_hub::reclaim::ConditionalBlob> {
        Some(self)
    }

    fn the_write_hash_ledger(&self) -> Option<&WriteHashLedger> {
        Some(self.counters.the_hash_ledger())
    }

    // -- The sidecars of the manifest: the evidence lives in
    // the SAME bucket, under the convention of the manifest module
    // (`manifests/<hex>`). No second database: the census lists only
    // `blobs/`, so the evidence is never offered to the collector, and
    // the collector's path removes it with its content.

    async fn put_sidecar(&self, name: &str, bytes: &[u8]) -> Result<(), BlobError> {
        if !is_a_sidecar_name(name) {
            return Err(Self::unavailable(
                "keep the sidecar",
                format!("the name {name:?} is not of this store"),
            ));
        }
        self.client
            .put_object()
            .bucket(&self.config.bucket)
            .key(name)
            .body(ByteStream::from(bytes.to_vec()))
            .send()
            .await
            .map(|_| ())
            .map_err(|error| Self::unavailable("keep the sidecar", error))
    }

    async fn get_sidecar(&self, name: &str) -> Result<Option<Vec<u8>>, BlobError> {
        if !is_a_sidecar_name(name) {
            return Err(Self::unavailable(
                "read the sidecar",
                format!("the name {name:?} is not of this store"),
            ));
        }
        match self
            .client
            .get_object()
            .bucket(&self.config.bucket)
            .key(name)
            .send()
            .await
        {
            Ok(got) => {
                let body = got
                    .body
                    .collect()
                    .await
                    .map_err(|error| Self::unavailable("stream the sidecar", error))?;
                Ok(Some(body.into_bytes().to_vec()))
            }
            // Absent evidence is the conservative strict route's signal,
            // never a failure.
            Err(error) if is_not_found(&error) => Ok(None),
            Err(error) => Err(Self::unavailable("read the sidecar", error)),
        }
    }

    /// The bounded read of the sidecar on the object store: the head
    /// names the size BEFORE the body is asked, and the body itself is
    /// asked with a range that cannot carry more than one byte past the
    /// bound -- a sidecar past the evidence bound is refused without one
    /// byte of it moving.
    async fn get_sidecar_bounded(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, BlobError> {
        if !is_a_sidecar_name(name) {
            return Err(Self::unavailable(
                "read the sidecar",
                format!("the name {name:?} is not of this store"),
            ));
        }
        let Some(head) = self.head_key(name).await? else {
            return Ok(None);
        };
        if let Some(length) = head.content_length()
            && length > max_bytes as i64
        {
            return Err(BlobError::LengthMismatch {
                expected: max_bytes as u64,
                found: length.max(0) as u64,
            });
        }
        let got = self
            .client
            .get_object()
            .bucket(&self.config.bucket)
            .key(name)
            .range(format!("bytes=0-{}", max_bytes))
            .send()
            .await
            .map_err(|error| Self::unavailable("read the sidecar", error))?;
        let body = got
            .body
            .collect()
            .await
            .map_err(|error| Self::unavailable("stream the sidecar", error))?;
        let bytes = body.into_bytes();
        if bytes.len() > max_bytes {
            // The head lied or the object grew under the reader: what
            // arrived past the bound is a refusal, never evidence.
            return Err(BlobError::LengthMismatch {
                expected: max_bytes as u64,
                found: bytes.len() as u64,
            });
        }
        Ok(Some(bytes.to_vec()))
    }

    async fn remove_sidecar(&self, name: &str) -> Result<(), BlobError> {
        if !is_a_sidecar_name(name) {
            return Err(Self::unavailable(
                "remove the sidecar",
                format!("the name {name:?} is not of this store"),
            ));
        }
        match self
            .client
            .delete_object()
            .bucket(&self.config.bucket)
            .key(name)
            .send()
            .await
        {
            Ok(_) => Ok(()),
            // What is not there is already gone: the lifecycle path does
            // not care about ghosts.
            Err(error) if is_not_found(&error) => Ok(()),
            Err(error) => Err(Self::unavailable("remove the sidecar", error)),
        }
    }
}

/// The key of a content item inside the blob prefix.
pub(crate) fn blob_key(digest: &ContentDigest) -> String {
    let hex = &digest.value;
    format!("{BLOB_PREFIX}/{}/{}/{}", &hex[..2], &hex[2..4], hex)
}

/// The key of an in-progress write: it lives in the staging prefix,
/// outside the blob space, until the commit publishes it.
fn new_staging_key() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("staging/{}-{nanos:x}-{counter:x}", std::process::id())
}

/// The result of uploading a part: its number and the etag that the
/// store returned, with which the commit claims it.
type UploadedPart = Result<CompletedPart, BlobError>;

/// A part in flight: the worker that uploads it.
///
/// The reservation that names the part's bytes lives INSIDE the worker,
/// not beside it: the reservation's life is the work's life. It returns
/// exactly once, when the work really ends -- uploaded, failed, or
/// collected by the runtime after the abort -- and never before.
///
/// The handle's drop REQUESTS the task's termination, so a wait that is
/// cancelled -- or a session that dies -- asks the worker to stop
/// instead of leaving it writing against a session that no longer
/// exists. The request is delivered by the runtime, which collects the
/// task; the reservation the task carries returns with it.
struct PartWorker {
    handle: Option<tokio::task::JoinHandle<UploadedPart>>,
}

impl PartWorker {
    /// The worker of the given task.
    fn of(handle: tokio::task::JoinHandle<UploadedPart>) -> Self {
        Self {
            handle: Some(handle),
        }
    }

    /// Waits for the worker within the given window. When the window
    /// expires, the worker is stopped AND joined before the verdict
    /// travels: the part's bytes reservation returns only then, and no
    /// part that was given up for lost is ever recorded.
    async fn wait_for(&mut self, within: Duration) -> Result<CompletedPart, BlobError> {
        let outcome = {
            let handle = self
                .handle
                .as_mut()
                .expect("the worker of the part is still waiting");
            tokio::time::timeout(within, handle).await
        };
        match outcome {
            Ok(Ok(Ok(part))) => Ok(part),
            Ok(Ok(Err(error))) => Err(error),
            Ok(Err(joined)) => Err(S3BlobStore::unavailable("join the part upload", joined)),
            Err(_elapsed) => {
                // The wait is over and the verdict is the timeout; the
                // worker dies here, joined, before the verdict travels.
                // The part it may have written on the server is not
                // recorded, so no complete ever claims it: the
                // session's own abort -- or the reaper at worst --
                // closes the upload it belonged to.
                self.stop().await;
                Err(S3BlobStore::unavailable(
                    "upload a part",
                    "the object store did not answer within the timeout",
                ))
            }
        }
    }

    /// Stops the worker and waits until it is really gone.
    async fn stop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl Drop for PartWorker {
    fn drop(&mut self) {
        // The worker does not outlive whoever held it: the request to
        // stop travels to the runtime, which collects the task. The
        // reservation the task carries returns with that collection --
        // not before, and not twice.
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// The write route a session was opened for. The route is
/// decided once, at the session's open -- staging by default, direct
/// only through `begin_declared` over a profile that accredits the
/// conditional complete -- and the commit reads it; nothing re-decides
/// it mid-flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteRoute {
    /// The multipart is born on a staging key, outside the blob space,
    /// and the publication is complete + copy. Every profile can run it;
    /// the ones that cannot prove a precondition run ONLY it.
    Staging,
    /// The multipart is born directly on the CAS key the declared digest
    /// names, and the publication is ONE conditioned complete. It
    /// demands the whole precondition set and it is never guessed.
    Direct,
}

/// An in-progress write over a multipart upload.
///
/// The bytes accumulate in a buffer up to `part_size`; when it fills, the
/// part flies to the store **with its Content-MD5**, so that the
/// integrity condition is checked by the server and not by us at the
/// end. There cannot be more than `max_inflight_parts` parts in flight: that
/// is the session's memory budget, and exceeding it means waiting, not
/// accumulating.
///
/// The upload itself is LAZY: it materializes when the first
/// part flies. A write that ends under the small threshold never
/// materializes it -- the commit publishes the buffer with one
/// conditional PUT -- so a small object, an empty one included, creates
/// no multipart upload at all.
///
/// The commit **completes nothing that does not add up**: it waits for the parts in
/// flight, checks length and digest against what was declared and, if anything
/// differs, aborts the whole upload. An abort deletes the store's staging:
/// no visible reference remains, not even a half object.
pub struct S3BlobWriteSession {
    client: Client,
    config: S3BlobConfig,
    /// The policy of the store that opened this session: the declared
    /// matrix bound to the version the deployment declares it runs. The
    /// session asks the SAME policy its store asks, so a session and
    /// its store can never disagree about what is accredited.
    policy: S3Policy,
    gate: Arc<tokio::sync::Mutex<()>>,
    /// The route's counters, shared with the store: every
    /// operation the session spends is one increment the snapshot sees.
    counters: Arc<WriteRouteCounters>,
    /// The read route's counters, shared with the store:
    /// the reads the session's own paths spend (a stamp's HEAD, a
    /// verification) count where every other read counts.
    read_counters: Arc<ReadRouteCounters>,
    /// The key the upload lives on: a staging key outside the blob
    /// space, or -- direct route -- the CAS key of the declared digest.
    upload_key: String,
    /// The upload id once the upload materializes; `None` while every
    /// byte is still only in this process.
    upload_id: Option<String>,
    /// The route decided at open.
    route: WriteRoute,
    /// The digest the direct route declared at open; the create stamps
    /// the CAS key with it and the commit proves the complete hash
    /// against it.
    expected: Option<ContentDigest>,
    /// The budget the session draws from; `None` keeps the
    /// store as it always was.
    budget: Option<std::sync::Arc<dyn TransferBudget>>,
    /// The sessions-class slot the session holds: it dies with the
    /// session -- commit, abort, or drop -- and the class admits whoever
    /// follows.
    _session_slot: Option<Box<dyn SessionGuard>>,
    /// The bytes reservation of the part BEING BUILT, up to `part_size`.
    buffer_budget: Option<Box<dyn BytesGuard>>,
    buffer: Vec<u8>,
    pending: VecDeque<PartWorker>,
    completed: Vec<CompletedPart>,
    part_number: i32,
    hasher: Sha256,
    written: u64,
    open: bool,
    /// The registry's journal is what decides the multipart's destination:
    /// the handle's Drop does **not** abort it.
    durable: bool,
    /// Whether the local hasher covers the whole staging. A multipart reopened
    /// cold does not see again the parts that already flew: its local digest
    /// is partial, and the commit has to check the bytes against the
    /// store, not against the hasher.
    covers_all: bool,
}

impl S3BlobWriteSession {
    /// The store view this session acts through: the same client, the
    /// same configuration, the same capabilities and the same gate, with
    /// the route's counters shared. The publication paths call the
    /// store's own settled logic -- the one occupant criterion and the
    /// one settlement -- instead of a parallel one.
    fn the_store_view(&self) -> S3BlobStore {
        S3BlobStore {
            client: self.client.clone(),
            config: self.config.clone(),
            policy: self.policy.clone(),
            gate: Arc::clone(&self.gate),
            counters: Arc::clone(&self.counters),
            read_counters: Arc::clone(&self.read_counters),
        }
    }

    /// Materializes the multipart upload, the first time a part needs it
    ///. Before that moment there is nothing in the store: no
    /// object, no upload, nothing to clean. The direct route's create
    /// carries the digest stamp -- the complete publishes in place and
    /// no later copy stamps the object.
    async fn ensure_upload(&mut self) -> Result<(), BlobError> {
        if self.upload_id.is_some() {
            return Ok(());
        }
        let mut request = self
            .client
            .create_multipart_upload()
            .bucket(&self.config.bucket)
            .key(&self.upload_key);
        if self.route == WriteRoute::Direct {
            let digest = self.expected.as_ref().ok_or_else(|| {
                S3BlobStore::unavailable(
                    "open the direct upload",
                    "the direct session carries no declared digest",
                )
            })?;
            request = request.set_metadata(Some(S3BlobStore::the_stamp_map(digest)));
        }
        let created = request
            .send()
            .await
            .map_err(|error| S3BlobStore::unavailable("open the staging upload", error))?;
        let upload_id = created
            .upload_id()
            .map(|id| id.to_string())
            .unwrap_or_default();
        if upload_id.is_empty() {
            return Err(S3BlobStore::unavailable(
                "open the staging upload",
                "the object store gave no upload id",
            ));
        }
        self.counters.the_multipart_created();
        self.upload_id = Some(upload_id);
        Ok(())
    }

    /// The upload dies here, whatever route it was born on: the abort is
    /// best effort -- a failed abort leaves a leftover the reaper
    /// collects -- but it is always counted.
    async fn drop_the_upload(&mut self) {
        let Some(upload_id) = self.upload_id.take() else {
            return;
        };
        let client = self.client.clone();
        let bucket = self.config.bucket.clone();
        let key = self.upload_key.clone();
        let counters = Arc::clone(&self.counters);
        let _ = tokio::spawn(async move {
            counters.the_aborted();
            let _ = client
                .abort_multipart_upload()
                .bucket(&bucket)
                .key(&key)
                .upload_id(&upload_id)
                .send()
                .await;
        })
        .await;
    }

    /// Launches the complete part that fills the buffer, waiting if there are already
    /// too many in flight.
    async fn flush_part(&mut self, last: bool) -> Result<(), BlobError> {
        if self.buffer.is_empty() {
            // Nothing is being built: the reservation of the part being
            // built returns. A part already flew its own
            // reservation, tied to its PendingPart.
            drop(self.buffer_budget.take());
            return Ok(());
        }
        if !last && self.buffer.len() < self.config.part_size {
            return Ok(());
        }
        // The session's own memory shape is enforced by waiting, not by
        // accumulating.
        while self.pending.len() >= self.config.max_inflight_parts {
            let worker = self
                .pending
                .pop_front()
                .expect("habia trozos en vuelo para esperar");
            self.collect_a_part(worker, self.config.the_part_timeout)
                .await?;
        }
        // The upload materializes HERE, the first time a part flies --
        // never at open: a write that ends small never creates
        // one, and opening a session touches no object store. A failed
        // materialization leaves the buffer whole, exactly where it was.
        self.ensure_upload().await?;
        let bytes = std::mem::take(&mut self.buffer);
        // The part being built hands its reservation to the part flying;
        // the NEXT part being built reserves its own bytes BEFORE the
        // part spawns, so a saturated class is a named refusal and the
        // buffer goes back where it was.
        let flying_budget = self.buffer_budget.take();
        if !last {
            match &self.budget {
                Some(budget) => match budget.try_reserve_bytes(self.config.part_size) {
                    Some(guard) => self.buffer_budget = Some(guard),
                    None => {
                        // The refusal puts the session back EXACTLY where
                        // it was: the buffer bytes come back AND the
                        // reservation that names them -- dropping
                        // `flying_budget` here would leave a live buffer
                        // unreserved, and a retried append would fly a
                        // part with `_budget: None`, undercounting the
                        // class for good.
                        self.buffer = bytes;
                        self.buffer_budget = flying_budget;
                        return Err(S3BlobStore::the_budget_saturated(
                            "reserve the part being built",
                        ));
                    }
                },
                None => self.buffer_budget = None,
            }
        }
        self.part_number += 1;
        let number = self.part_number;
        let client = self.client.clone();
        let bucket = self.config.bucket.clone();
        let key = self.upload_key.clone();
        let upload_id = self.upload_id.clone().unwrap_or_default();
        // The same gate as `conditional_put`: the part's integrity
        // condition travels only where the declaration accredits it.
        // Unaccredited, the header is NOT sent -- a backend that would
        // refuse it cannot kill the part with an unnamed error -- and
        // the authority on the bytes remains the in-process hasher the
        // commit checks before completing.
        let accredits_checksum = self.policy.the_part_checksum().travels();
        // The part's attempt is counted where it is launched: a lost or
        // failed part is an operation spent, and the
        // route's witness does not lose it.
        self.counters.the_part_uploaded();
        let handle = tokio::spawn(async move {
            // The reservation the part carries belongs to the WORK, not
            // to whoever holds the handle: it travels inside the task
            // and returns when the task really ends -- uploaded, failed
            // or collected by the runtime -- never before.
            let _reservation = flying_budget;
            let mut request = client
                .upload_part()
                .bucket(&bucket)
                .key(&key)
                .upload_id(&upload_id)
                .part_number(number);
            if accredits_checksum {
                request = request.content_md5(S3BlobStore::content_md5(&bytes));
            }
            let sent = request
                .body(ByteStream::from(bytes))
                .send()
                .await
                .map_err(|error| S3BlobStore::unavailable("upload a part", error))?;
            Ok(CompletedPart::builder()
                .part_number(number)
                .set_e_tag(sent.e_tag().map(|etag| etag.to_string()))
                .build())
        });
        // The flying part keeps its bytes reservation until its work
        // ends.
        self.pending.push_back(PartWorker::of(handle));
        Ok(())
    }

    /// Collects a finished part and records it for the commit. The wait
    /// owns the part's worker: the worker stays here the whole time, so
    /// an expired wait is not a detach -- the task is aborted and joined
    /// BEFORE the verdict travels, and the part's bytes reservation is
    /// released only then. A part given up for lost never keeps writing
    /// with its bytes already returned to the budget.
    async fn collect_a_part(
        &mut self,
        mut worker: PartWorker,
        within: Duration,
    ) -> Result<(), BlobError> {
        let part = worker.wait_for(within).await?;
        self.completed.push(part);
        Ok(())
    }

    /// Discards the in-progress write: aborts the upload -- if it ever
    /// materialized -- and publishes nothing. The parts in flight are
    /// stopped AND joined before the discard returns, so no worker
    /// writes against a session that is already gone.
    async fn discard(&mut self) {
        self.open = false;
        self.buffer.clear();
        while let Some(mut worker) = self.pending.pop_front() {
            worker.stop().await;
        }
        self.drop_the_upload().await;
    }

    /// The cold session's verification of the completed staging, **by
    /// stream**.
    ///
    /// One GET over the staging key, whose own body is consumed chunk by
    /// chunk -- the transport's buffers, never the object whole --, the
    /// SHA-256 computed incrementally inside that pass, and the length
    /// settled twice: the content-length the response declared and the
    /// bytes actually streamed. A body that ends short is a length lie
    /// (`LengthMismatch`); a digest that does not match what the journal
    /// carried is a content lie (`DigestMismatch`). The verdicts are the
    /// same names the rest of the store speaks, and nothing here grows
    /// with the size of the artifact.
    async fn verify_the_staged_by_stream(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        let staged = self
            .client
            .get_object()
            .bucket(&self.config.bucket)
            .key(&self.upload_key)
            .send()
            .await
            .map_err(|error| S3BlobStore::unavailable("read the staged content", error))?;
        let declared_length = staged
            .content_length
            .map(|length| length.max(0) as u64)
            .ok_or_else(|| {
                S3BlobStore::unavailable(
                    "read the staged content",
                    "the object store served no content-length",
                )
            })?;
        // The cold publication's verification hasher is a deliberate
        // start: counted, never hidden.
        self.counters.one_more_hasher();
        let mut hasher = Sha256::new();
        let mut streamed = 0u64;
        let mut body = staged.body;
        loop {
            match body.try_next().await {
                Ok(Some(chunk)) => {
                    hasher.update(&chunk);
                    streamed += chunk.len() as u64;
                    if streamed > declared_length {
                        return Err(BlobError::LengthMismatch {
                            expected: declared_length,
                            found: streamed,
                        });
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    return Err(S3BlobStore::unavailable("stream the staged content", error));
                }
            }
        }
        if streamed != declared_length {
            return Err(BlobError::LengthMismatch {
                expected: declared_length,
                found: streamed,
            });
        }
        let found = ContentDigest::sha256(hex_of(&hasher.finalize()));
        if found != *digest {
            return Err(BlobError::DigestMismatch {
                expected: digest.clone(),
                found,
            });
        }
        Ok(())
    }

    /// Publishes the validated content under its digest key.
    ///
    /// S3 completes the multipart upload on the key where it was born (the
    /// staging one), so publishing is two atomic server-side steps:
    /// complete, and copy the result to the digest key. The copy
    /// is server-side: the bytes do not pass through the process again. And the
    /// staging is deleted right afterwards: what was not deleted is expired by the
    /// bucket lifecycle, never by the blob collector.
    ///
    /// The copy goes with the no-overwrite condition that the backend
    /// offers (measured: `If-None-Match: *` on the destination in
    /// RustFS and LocalStack; if a backend does not support it, the backend
    /// degrades to the copy without condition: deduplicating by content remains
    /// true, not overwriting does not). The 412 is not a failure: two
    /// concurrent sessions of the same content is exactly the case
    /// that the condition resolves, and the loser checks the winner with
    /// the same honest criterion as the `put` path.
    /// Publishes the validated content under its digest key -- the
    /// STAGING route: the multipart was born on a staging key,
    /// so the publication is two atomic server-side steps, the complete
    /// and the copy. The direct route's publication is
    /// [`S3BlobWriteSession::publish_direct`]; the small route's is
    /// [`S3BlobWriteSession::publish_small`].
    ///
    /// The copy is server-side: the bytes do not pass through the process
    /// again. And the staging is deleted right afterwards: what was not
    /// deleted is expired by the bucket lifecycle, never by the blob
    /// collector.
    ///
    /// The copy goes with the no-overwrite condition that the backend
    /// offers (measured: `If-None-Match: *` on the destination in
    /// RustFS and LocalStack; if a backend does not support it, the backend
    /// degrades to the copy without condition: deduplicating by content remains
    /// true, not overwriting does not). The 412 is not a failure: two
    /// concurrent sessions of the same content is exactly the case
    /// that the condition resolves, and the loser checks the winner with
    /// the same honest criterion as the `put` path.
    async fn publish(&self, target: &str, digest: &ContentDigest) -> Result<(), BlobError> {
        // PHASE ONE, OFF THE BARRIER: the complete and the
        // cold verification live on the STAGING key, which the collector
        // never lists -- the fence only concerns the CAS key. An
        // independent publication's complete, a concurrent cold
        // verification, or a GC pass no longer wait behind THIS
        // session's copy: the whole network phase of the staging route
        // is no longer one global serialization.
        let upload_id = self.upload_id.clone().ok_or_else(|| {
            S3BlobStore::unavailable(
                "complete the upload",
                "the staging upload never materialized and its commit has parts",
            )
        })?;
        let mut parts = self.completed.clone();
        parts.sort_by_key(CompletedPart::part_number);
        self.counters.the_complete_attempted();
        self.client
            .complete_multipart_upload()
            .bucket(&self.config.bucket)
            .key(&self.upload_key)
            .upload_id(&upload_id)
            .multipart_upload(
                CompletedMultipartUpload::builder()
                    .set_parts(Some(parts))
                    .build(),
            )
            .send()
            .await
            .map_err(|error| S3BlobStore::unavailable("complete the upload", error))?;
        // The honest verification of a cold-reopened session (the
        // handle's `covers_all` flag): its local hasher did not pass through the
        // parts that another replica uploaded, so the commit could not
        // compare a partial digest against what was declared (it would give a false
        // `DigestMismatch` and abort a good upload). The already completed
        // staging object is verified BY STREAM **before** it is
        // copied to the blob key: the GET's own body is consumed chunk by
        // chunk, the digest is computed incrementally inside that pass and
        // the length is settled against the content-length the store
        // declared. The process never holds the staged object whole.
        // What does not add up is not published. The pass reads the
        // staging key: still off the barrier.
        if !self.covers_all
            && let Err(error) = self.verify_the_staged_by_stream(digest).await
        {
            // A transport failure is not a verdict about the content: the
            // staging stays, and whoever reconciles -- the reaper, the
            // sweep -- decides its fate. A content verdict -- the object is
            // not what was declared -- deletes the staging: nothing is
            // copied and no reference remains. A blob with a digest that is
            // not its own is not a blob.
            if !matches!(error, BlobError::Unavailable(_)) {
                let _ = self
                    .client
                    .delete_object()
                    .bucket(&self.config.bucket)
                    .key(&self.upload_key)
                    .send()
                    .await;
            }
            return Err(error);
        }
        // PHASE TWO, UNDER THE BARRIER: what travels
        // conditioned is what the declaration accredits -- the
        // destination condition of the simple copy and the complete
        // condition of the multipart copy. Unaccredited, the write is
        // unconditional and the destination is **verified** afterwards
        // by the same settle criterion -- the publication is correct
        // without accrediting create-if-absent, and a backend that
        // accepts and ignores a condition finds nothing to ignore.
        //
        // The copy AND its settle are the CAS key's mutations -- write,
        // renew, or repair -- and that is exactly what the collector's
        // look-and-delete has to be atomic against. The barrier covers
        // no more than that, and the passage is counted with its wait.
        let gate = Arc::clone(&self.gate);
        let wait_started = std::time::Instant::now();
        let barrier = gate.lock().await;
        self.counters.the_gate_waited(wait_started.elapsed());
        let conditional_copy = self.policy.the_conditional_copy_destination().travels();
        let conditional_complete = self.policy.the_conditional_complete().travels();
        let attempt: Result<TheWrite, BlobError> = if self.written > MAX_SIMPLE_COPY {
            self.copy_as_multipart(target, digest, conditional_complete)
                .await
        } else if conditional_copy {
            // The copy is server-side: the bytes do not pass through
            // the process again, and it only goes in if the destination is free.
            self.counters.the_copied();
            match self
                .client
                .copy_object()
                .bucket(&self.config.bucket)
                .key(target)
                .copy_source(format!("{}/{}", self.config.bucket, self.upload_key))
                .set_metadata(Some(S3BlobStore::the_stamp_map(digest)))
                .metadata_directive(aws_sdk_s3::types::MetadataDirective::Replace)
                .if_none_match("*")
                .send()
                .await
            {
                Ok(_) => Ok(TheWrite::Landed { proven_free: true }),
                Err(error) if is_precondition_failed(&error) => {
                    Ok(TheWrite::Refused(the_refusal_of(&error)))
                }
                // The copy's answer never arrived: the attempt is
                // settled by looking at the destination, never by
                // failing on the spot.
                Err(_) => Ok(TheWrite::AckLost),
            }
        } else {
            self.copy_unconditioned(target, digest).await
        };
        let copied = match attempt? {
            // The conditioned copy went in where the server proves the
            // destination was free: done.
            TheWrite::Landed { proven_free: true } => {
                self.counters.the_written_under_condition();
                Ok(())
            }
            // The write went in without a proven condition, or someone
            // published first under the condition -- or the answer
            // never arrived. Whether the destination holds THIS
            // content is settled by the store's one strategy: the
            // occupant is looked at, proven by its bytes where they
            // answer, repaired where it is proven foreign, and never
            // rewritten blind. The bytes are NOT in the process (they
            // are in the store, under the already completed staging
            // key), so the staging is only dropped AFTER this settles:
            // the repair copies from it. The store view is cheap (the
            // client is an Arc) and shares the barrier.
            write @ (TheWrite::Landed { proven_free: false }
            | TheWrite::Refused(_)
            | TheWrite::AckLost) => {
                let store = self.the_store_view();
                let the_length = Some(self.written);
                match write {
                    TheWrite::Landed { .. } => {
                        let repair = async {
                            self.copy_unconditioned(target, digest)
                                .await
                                .map(|_: TheWrite| ())
                        };
                        store
                            .the_unproven_write_settlement(digest, the_length, None, repair)
                            .await
                    }
                    write => {
                        let repair = async {
                            self.copy_unconditioned(target, digest)
                                .await
                                .map(|_: TheWrite| ())
                        };
                        store
                            .the_settlement(digest, the_length, None, write, repair)
                            .await
                    }
                }
                .map(|_| ())
            }
        };
        drop(barrier);
        // PHASE THREE, OFF THE BARRIER: the staging dies -- but only
        // when the publication has a TERMINAL verdict. A publication
        // whose fate is not settled -- the answer lost, the settlement
        // unable to look, the repair that did not land -- keeps its
        // staging: it is the material the reconciliation needs, and
        // the reaper closes it when nobody reconciles it. The settle
        // already copied from it if a repair had to, and the staging
        // key is the collector's blind spot either way.
        match copied {
            Ok(()) => {
                // The cleanup is a result of its OWN: the publication's
                // verdict does not change because the staging was not
                // dropped, and a failure to drop it is counted, not
                // turned into the publication's failure.
                match self
                    .client
                    .delete_object()
                    .bucket(&self.config.bucket)
                    .key(&self.upload_key)
                    .send()
                    .await
                {
                    Ok(_) => {
                        self.counters.the_staging_dropped();
                    }
                    Err(_error) => {
                        self.counters.the_staging_drop_failed();
                    }
                }
                Ok(())
            }
            // The publication has no terminal verdict: its own error
            // travels, and the staging stays for the reconciliation.
            Err(error) => Err(error),
        }
    }

    /// The SMALL route's publication: the whole content is
    /// still in this process -- no part ever flew -- and ONE conditional
    /// PUT publishes it directly on the CAS key. No multipart upload was
    /// ever created, the complete and the copy do not exist: one write,
    /// where the staging route spends four.
    ///
    /// The publication is the store's one small strategy -- the same
    /// `the_small_publication` the `put` path runs --, and here it is
    /// even cheaper on the settle: the bytes are in process, so the
    /// occupant's check reads them instead of repairing blind. What
    /// does not add up is repaired, never presented as a dedupe; the
    /// healthy object of another publisher is proven and not touched.
    ///
    /// THE BARRIER: the PUT and its settle ARE the CAS
    /// key's mutations -- write, renew, or repair --, so the phase takes
    /// the publication barrier for exactly that, and its passage is
    /// counted with its wait.
    async fn publish_small(&self, digest: &ContentDigest, bytes: Bytes) -> Result<(), BlobError> {
        let gate = Arc::clone(&self.gate);
        let wait_started = std::time::Instant::now();
        let barrier = gate.lock().await;
        self.counters.the_gate_waited(wait_started.elapsed());
        let store = self.the_store_view();
        let outcome = store.the_small_publication(digest, bytes).await.map(|_| ());
        drop(barrier);
        outcome
    }

    /// The DIRECT route's publication: the multipart was
    /// born on the CAS key the declared digest names, every byte passed
    /// through this session's hasher, and the publication is ONE
    /// conditioned complete -- `If-None-Match: *` on the final key, the
    /// atomic point that proves the destination was free. No copy, no
    /// staging to delete; the object appears whole or never appears.
    ///
    /// The preconditions, each enforced, never assumed:
    /// - the **full-hash proof**: the local hasher must cover every byte
    ///   that flew and must equal what was declared. A cold-resumed
    ///   direct session cannot prove it (its parts are not an object to
    ///   stream back), and a session without proof does NOT complete the
    ///   final key -- it aborts and names the redo;
    /// - the **condition**: only a profile that accredits
    ///   `ConditionalMultipartComplete` opened this session; the complete
    ///   always travels conditioned.
    ///
    /// The loser's policy, bounded and blind-writing-proof: the refusal
    /// is not a failure but a race, the winner is verified (its stamp
    /// where accredited, its bytes by stream otherwise), and
    /// - the winner IS the content (the concurrent publisher, or the
    ///   lost ack of a retry): dedupe, our upload dies, the digest is
    ///   returned -- nothing is lost and nothing is rewritten;
    /// - the winner is NOT the content (a corrupt or foreign object):
    ///   the corruption is NAMED -- `Corrupted`, with both digests -- and
    ///   our upload dies; the object is not touched and no dedupe is
    ///   presented. The direct route has no second write to give (a
    ///   refused complete consumed this upload on measured backends), so
    ///   the repair is the settled routes' work -- the `put` route's
    ///   settle reads and repairs, the staging route's settle copies;
    /// - the winner cannot be verified or has raced away (the store
    ///   fails mid-check, the destination vanishes): our upload dies,
    ///   the verdict is `Unavailable` and retryable -- bounded, honest,
    ///   never a silent overwrite.
    async fn publish_direct(&mut self, declared: &ContentDigest) -> Result<(), BlobError> {
        let upload_id = self.upload_id.clone().ok_or_else(|| {
            S3BlobStore::unavailable(
                "complete the direct upload",
                "the direct upload never materialized and its commit has parts",
            )
        })?;
        let key = self.upload_key.clone();
        // The full-hash proof. Without it the final key is never
        // completed: the abort is the redo, and the reason names it.
        if !self.covers_all {
            self.abort_the_upload(&key, &upload_id).await;
            return Err(S3BlobStore::unavailable(
                "complete the direct upload",
                "a cold-resumed direct session cannot prove the full digest, \
                 and without the proof the final key is not completed: the \
                 upload is redone",
            ));
        }
        let found = ContentDigest::sha256(hex_of(&self.hasher.clone().finalize()));
        if found != *declared {
            self.abort_the_upload(&key, &upload_id).await;
            return Err(BlobError::DigestMismatch {
                expected: declared.clone(),
                found,
            });
        }
        // THE BARRIER, taken after the local
        // preconditions and held through the resolution: the conditioned
        // complete IS the CAS key's write -- the one mutation the
        // collector's look-and-delete has to be atomic against -- and
        // the loser's verdict settles what that write raced with. The
        // passage is counted with its wait. The barrier is
        // a local guard: whatever way this function leaves, the
        // publication is over before the collector can act.
        let gate = Arc::clone(&self.gate);
        let wait_started = std::time::Instant::now();
        // The guard rides to the end of the resolution: named with the
        // underscore because its VALUE is never read -- its existence is
        // the fence.
        let _barrier = gate.lock().await;
        self.counters.the_gate_waited(wait_started.elapsed());
        // ONE conditioned complete: the publication, the race, or the
        // lost acknowledgment. The loser resolves the refusal -- and
        // the missing answer -- by settling the winner with the store's
        // one criterion -- never by writing over it blind.
        match self.complete_the_direct(&key, &upload_id).await? {
            TheWrite::Landed { .. } => {
                // Published in place: the upload is consumed, there is
                // nothing to abort and no staging to delete.
                self.counters.the_written_under_condition();
                let _ = self.upload_id.take();
                Ok(())
            }
            write @ (TheWrite::Refused(_) | TheWrite::AckLost) => {
                match write {
                    TheWrite::Refused(TheRefusal::Precondition) => {
                        self.counters.the_refused_precondition()
                    }
                    TheWrite::Refused(TheRefusal::Conflict) => self.counters.the_refused_conflict(),
                    _ => self.counters.the_refused_lost_ack(),
                }
                match self.the_winner_verdict(declared).await {
                    // The concurrent publisher or the lost answer's own
                    // write: the content is there, under the key it
                    // belongs to. Dedupe, our upload dies -- nothing is
                    // lost and nothing is rewritten.
                    WinnerVerdict::IsTheContent => {
                        self.counters.the_settled_deduplicated();
                        self.abort_the_upload(&key, &upload_id).await;
                        Ok(())
                    }
                    // A corrupt or foreign object holds the key. The direct
                    // route names it and does not touch it: no dedupe is
                    // presented and nothing is overwritten; the repair is
                    // the settled routes' work.
                    WinnerVerdict::IsCorrupt { found } => {
                        self.abort_the_upload(&key, &upload_id).await;
                        Err(BlobError::Corrupted {
                            expected: declared.clone(),
                            found,
                        })
                    }
                    // The destination raced away between the refusal and the
                    // check -- or the store could not settle the question.
                    // Both are retryable verdicts, and neither is a content
                    // verdict: the upload dies, the publication is retried
                    // by whoever owns it.
                    WinnerVerdict::Gone | WinnerVerdict::Unverifiable(_) => {
                        self.counters.the_settled_unsettled();
                        self.abort_the_upload(&key, &upload_id).await;
                        Err(S3BlobStore::unavailable(
                            "complete the direct upload",
                            "the destination was refused, then it raced away or \
                             could not be verified: the upload is aborted and the \
                             publication is retried by whoever owns it",
                        ))
                    }
                }
            }
        }
    }

    /// The conditioned complete of the direct route. The attempt comes
    /// back typed: the publication, the 412/409 family -- the
    /// destination was occupied when the complete landed, the race the
    /// loser settles -- or the answer that never arrived, which the
    /// look settles. The store must accredit the conditional complete
    /// for this header to travel: the direct route is only ever opened
    /// over a declaration that does.
    async fn complete_the_direct(&self, key: &str, upload_id: &str) -> Result<TheWrite, BlobError> {
        let mut parts = self.completed.clone();
        parts.sort_by_key(CompletedPart::part_number);
        let mut request = self
            .client
            .complete_multipart_upload()
            .bucket(&self.config.bucket)
            .key(key)
            .upload_id(upload_id)
            .multipart_upload(
                CompletedMultipartUpload::builder()
                    .set_parts(Some(parts))
                    .build(),
            );
        if self.policy.the_conditional_complete().travels() {
            request = request.if_none_match("*");
        }
        self.counters.the_complete_attempted();
        match request.send().await {
            Ok(_) => Ok(TheWrite::Landed { proven_free: true }),
            Err(error) if is_precondition_failed(&error) => {
                Ok(TheWrite::Refused(the_refusal_of(&error)))
            }
            Err(_) => Ok(TheWrite::AckLost),
        }
    }

    /// The raw header of the session's key: the same HEAD the store's
    /// settle uses, through the same view.
    async fn head_key(
        &self,
        key: &str,
    ) -> Result<Option<aws_sdk_s3::operation::head_object::HeadObjectOutput>, BlobError> {
        self.the_store_view().head_key(key).await
    }

    /// What the destination of a refused -- or unanswered -- direct
    /// complete holds: the winner is identified with the store's ONE
    /// settlement criterion -- its head's facts, its stamp where the
    /// declaration accredits it, its bytes where they must answer. What
    /// the store cannot settle is named, never guessed.
    async fn the_winner_verdict(&self, digest: &ContentDigest) -> WinnerVerdict {
        let head = match self.head_key(&self.upload_key).await {
            Ok(head) => head,
            Err(error) => return WinnerVerdict::Unverifiable(error.to_string()),
        };
        let Some(head) = head else {
            return WinnerVerdict::Gone;
        };
        let store = self.the_store_view();
        match store
            .the_occupant_verdict(digest, head, Some(self.written), None)
            .await
        {
            Ok(TheOccupant::IsTheContent { .. }) => WinnerVerdict::IsTheContent,
            // The head voided the shortcut without naming a digest --
            // a length that lied against the session's own count: the
            // bytes name what the key actually holds.
            Ok(TheOccupant::IsOther { found: None }) => {
                match store.the_streamed_digest(&self.upload_key, None).await {
                    Ok(found) => WinnerVerdict::IsCorrupt { found },
                    Err(reason) => WinnerVerdict::Unverifiable(reason.to_string()),
                }
            }
            Ok(TheOccupant::IsOther { found: Some(found) }) => WinnerVerdict::IsCorrupt { found },
            Ok(TheOccupant::Gone) => WinnerVerdict::Gone,
            Err(reason) => WinnerVerdict::Unverifiable(reason.to_string()),
        }
    }

    /// The session's own upload dies: the bounded loser's cleanup, and
    /// the abort is counted.
    async fn abort_the_upload(&self, key: &str, upload_id: &str) {
        self.counters.the_aborted();
        let _ = self
            .client
            .abort_multipart_upload()
            .bucket(&self.config.bucket)
            .key(key)
            .upload_id(upload_id)
            .send()
            .await;
    }

    /// The server-side copy without the condition: the repair path
    /// of a publication, when the pre-existing object is not the content.
    async fn copy_unconditioned(
        &self,
        target: &str,
        digest: &ContentDigest,
    ) -> Result<TheWrite, BlobError> {
        if self.written > MAX_SIMPLE_COPY {
            return self.copy_as_multipart(target, digest, false).await;
        }
        self.counters.the_copied();
        self.client
            .copy_object()
            .bucket(&self.config.bucket)
            .key(target)
            .copy_source(format!("{}/{}", self.config.bucket, self.upload_key))
            .set_metadata(Some(S3BlobStore::the_stamp_map(digest)))
            .metadata_directive(aws_sdk_s3::types::MetadataDirective::Replace)
            .send()
            .await
            .map(|_| TheWrite::Landed { proven_free: false })
            .map_err(|error| S3BlobStore::unavailable("repair the published blob", error))
    }

    /// Copy an object of more than five gigabytes: `CopyObject` does not reach
    /// that far, so the copy is done part by part, with ranges over the
    /// staging key. It is the same as what the mature deployer does with
    /// s3-sr-copy and here it cannot be an external step: the commit is all
    /// or nothing.
    ///
    /// The no-overwrite condition goes on the `Complete`: the
    /// destination does not exist until the multipart copy closes, which is the
    /// atomic point that S3 promises. The attempt comes back typed:
    /// landed under the proven-free condition, refused by the evaluated
    /// condition, or answered by nobody.
    async fn copy_as_multipart(
        &self,
        target: &str,
        digest: &ContentDigest,
        only_if_absent: bool,
    ) -> Result<TheWrite, BlobError> {
        // The copy draws the sessions class first, and every copy part
        // draws its bytes while it flies: the copies are parts
        // in preparation like any other.
        let _session_slot = match &self.config.budget {
            Some(budget) => match budget.try_open_session() {
                Some(slot) => Some(slot),
                None => return Err(S3BlobStore::the_budget_saturated("open the copy upload")),
            },
            None => None,
        };
        let created = self
            .client
            .create_multipart_upload()
            .bucket(&self.config.bucket)
            .key(target)
            .set_metadata(Some(S3BlobStore::the_stamp_map(digest)))
            .send()
            .await
            .map_err(|error| S3BlobStore::unavailable("open the copy upload", error))?;
        self.counters.the_multipart_created();
        let upload_id = created
            .upload_id()
            .map(|id| id.to_string())
            .unwrap_or_default();
        if upload_id.is_empty() {
            return Err(S3BlobStore::unavailable(
                "open the copy upload",
                "the object store gave no upload id",
            ));
        }
        let source = format!("{}/{}", self.config.bucket, self.upload_key);
        let mut parts = Vec::new();
        let mut number = 0i32;
        let mut start = 0u64;
        while start < self.written {
            number += 1;
            let end = (start + self.config.part_size as u64 - 1).min(self.written - 1);
            let _part_budget = match &self.config.budget {
                Some(budget) => match budget.try_reserve_bytes(self.config.part_size) {
                    Some(guard) => Some(guard),
                    None => {
                        self.counters.the_aborted();
                        let abort = self
                            .client
                            .abort_multipart_upload()
                            .bucket(&self.config.bucket)
                            .key(target)
                            .upload_id(&upload_id)
                            .send()
                            .await;
                        drop(abort);
                        return Err(S3BlobStore::the_budget_saturated("copy a part"));
                    }
                },
                None => None,
            };
            self.counters.the_part_copied();
            let sent = self
                .client
                .upload_part_copy()
                .bucket(&self.config.bucket)
                .key(target)
                .copy_source(&source)
                .upload_id(&upload_id)
                .part_number(number)
                .copy_source_range(format!("bytes={start}-{end}"))
                .send()
                .await;
            match sent {
                Ok(sent) => parts.push(
                    CompletedPart::builder()
                        .part_number(number)
                        .set_e_tag(
                            sent.copy_part_result()
                                .and_then(|r| r.e_tag())
                                .map(|etag| etag.to_string()),
                        )
                        .build(),
                ),
                Err(error) => {
                    self.counters.the_aborted();
                    let abort = self
                        .client
                        .abort_multipart_upload()
                        .bucket(&self.config.bucket)
                        .key(target)
                        .upload_id(&upload_id)
                        .send()
                        .await;
                    drop(abort);
                    return Err(S3BlobStore::unavailable("copy a part", error));
                }
            }
            // The copy part flew: its reservation dies with the iteration.
            drop(_part_budget);
            start = end + 1;
        }
        let mut request = self
            .client
            .complete_multipart_upload()
            .bucket(&self.config.bucket)
            .key(target)
            .upload_id(&upload_id)
            .multipart_upload(
                CompletedMultipartUpload::builder()
                    .set_parts(Some(parts))
                    .build(),
            );
        if only_if_absent {
            request = request.if_none_match("*");
        }
        self.counters.the_complete_attempted();
        match request.send().await {
            Ok(_) => Ok(TheWrite::Landed {
                proven_free: only_if_absent,
            }),
            Err(error) if only_if_absent && is_precondition_failed(&error) => {
                // The destination was already there: the copy was not needed. But the
                // multipart that we opened **on the destination key**
                // is still alive on the server, and its key is not
                // a staging one (the reaper does not look at it and `list_blobs` does not
                // see it). It is aborted here, before yielding the verdict to the
                // caller; leaving it would trade a harmless race for a
                // permanent leak of paid-for parts.
                self.counters.the_aborted();
                let _ = self
                    .client
                    .abort_multipart_upload()
                    .bucket(&self.config.bucket)
                    .key(target)
                    .upload_id(&upload_id)
                    .send()
                    .await;
                Ok(TheWrite::Refused(the_refusal_of(&error)))
            }
            Err(_) if only_if_absent => Ok(TheWrite::AckLost),
            Err(error) => Err(S3BlobStore::unavailable("finish the copy", error)),
        }
    }
}

/// How long a part may take, by default, before the session stops its
/// worker, joins it, gives the part up for lost and names the timeout.
/// The deployment can make it shorter per store
/// ([`S3BlobConfig::with_part_timeout`]); whatever the value, an
/// expired wait never leaves the part's task flying detached.
pub const UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);

/// What `CopyObject` serves in one go: above it, the publication
/// needs a multipart copy. Five gigabytes, the server maximum.
const MAX_SIMPLE_COPY: u64 = 5 * 1024 * 1024 * 1024;

#[async_trait::async_trait]
impl BlobWriteSession for S3BlobWriteSession {
    async fn append(&mut self, chunk: &[u8]) -> Result<(), BlobError> {
        if !self.open {
            return Err(BlobError::SessionClosed);
        }
        // The increment enters bounded: each copy fills the part the
        // reservation names and the part flies before more is taken
        // from the chunk, whatever its size. The buffer never grows
        // past `part_size`, and the accounting and the hasher only ever
        // cover bytes the session actually holds -- an append that
        // cannot fly its full part leaves the rest with the caller,
        // uncounted, instead of counting bytes it dropped.
        let mut consumed = 0usize;
        loop {
            if self.buffer.len() >= self.config.part_size {
                self.flush_part(false).await?;
            }
            if consumed >= chunk.len() {
                break;
            }
            let room = self.config.part_size - self.buffer.len();
            let take = room.min(chunk.len() - consumed);
            self.buffer
                .extend_from_slice(&chunk[consumed..consumed + take]);
            self.hasher.update(&chunk[consumed..consumed + take]);
            self.written += take as u64;
            consumed += take;
        }
        Ok(())
    }

    async fn commit(&mut self, expectation: CommitExpectation) -> Result<ContentDigest, BlobError> {
        if !self.open {
            return Err(BlobError::SessionClosed);
        }
        if expectation.digest.algorithm != DigestAlgorithm::Sha256 {
            self.discard().await;
            return Err(BlobError::UnsupportedAlgorithm(
                expectation.digest.algorithm.to_string(),
            ));
        }
        // THE ROUTE DECISION, taken once, at the commit, with
        // the facts settled: how many bytes the content has and whether
        // any of them ever flew.
        //
        // UNDER the small threshold with nothing flown, the content is
        // the buffer, whole: ONE conditional PUT publishes it and no
        // multipart upload ever exists -- the small route. (With
        // `threshold <= part_size` -- the constructor refuses anything
        // else -- a write under the threshold can never have flown a
        // part, because the buffer only flushes at `part_size`.)
        //
        // ABOVE the threshold with everything still buffered, the route
        // is the multipart one and the buffer flies NOW, as the parts it
        // would have flown anyway: an unknown size never grows outside
        // the budget, because the buffer was always the same
        // `part_size`-bounded reservation.
        //
        // Already-flying sessions -- parts flew, or the journal reopened
        // a cold one -- keep their route: staging (or the direct
        // session's own publication).
        let small_route = self.completed.is_empty()
            && self.pending.is_empty()
            && self.covers_all
            && self.written <= self.config.small_object_threshold as u64;
        if !small_route {
            // What remains last in the buffer is the final part, and the
            // final part is the only one that may be shorter than the
            // budget.
            self.flush_part(true).await?;
            while let Some(worker) = self.pending.pop_front() {
                self.collect_a_part(worker, self.config.the_part_timeout)
                    .await?;
            }
        }

        if self.written != expectation.length {
            self.discard().await;
            return Err(BlobError::LengthMismatch {
                expected: expectation.length,
                found: self.written,
            });
        }

        // The honest digest check. When the handle passed through
        // all the bytes, the local hasher is the truth and is compared
        // here, cheaply. When the session was reopened cold (the journal
        // declared it and another replica wrote the first parts), the
        // local hasher is **partial**: comparing it against what was declared
        // would give a false `DigestMismatch` and abort a good upload.
        // In that case the check is made by `publish` against the
        // already completed staging: the same honest verification, once,
        // at publication.
        let declared = expectation.digest;
        if self.covers_all {
            let found = ContentDigest::sha256(hex_of(&self.hasher.clone().finalize()));
            if found != declared {
                self.discard().await;
                return Err(BlobError::DigestMismatch {
                    expected: declared,
                    found,
                });
            }
        }
        // The direct route's key was fixed at OPEN, with the digest the
        // caller declared THEN: a commit naming another digest
        // is refused here, because completing the session's upload would
        // publish content-Y under key-X with the stamp of X -- the exact
        // corruption the route exists to forbid. The upload dies and the
        // mismatch is named with both digests; the staging route needs no
        // such guard, because its target key is computed from the
        // commit's own digest.
        if self.route == WriteRoute::Direct && self.expected.as_ref() != Some(&declared) {
            self.discard().await;
            return Err(BlobError::DigestMismatch {
                expected: self.expected.clone().unwrap_or_else(|| declared.clone()),
                found: declared,
            });
        }

        // THE BARRIER IS EACH ROUTE'S OWN: the fence the
        // collector needs is "the CAS key's mutations are atomic against
        // the collector's look-and-delete", and that is exactly what each
        // publication phase takes the barrier for -- the small PUT, the
        // direct complete, the staging copy and its settle. Everything
        // that is NOT a CAS-key mutation -- the staging complete, the
        // cold verification by stream, the staging's own cleanups -- runs
        // OFF the barrier, so an independent publication no longer waits
        // behind this one's whole network phase. The gate travels by its
        // Arc so the publication can still borrow the session mutably
        // (the direct loser mutates its own upload state).
        let target = blob_key(&declared);
        let outcome = if small_route {
            // The small route: one conditional PUT, the bytes in process.
            // A journaled session had materialized its upload for the
            // durable handle; with zero parts it dies here, best effort --
            // off the barrier, staging-key business. The buffer's own
            // bytes are the body: the reservation that named them covers
            // exactly what flies, and no duplicate is ever taken.
            let bytes = std::mem::take(&mut self.buffer);
            let outcome = self.publish_small(&declared, Bytes::from(bytes)).await;
            self.drop_the_upload().await;
            outcome
        } else if self.route == WriteRoute::Direct {
            self.publish_direct(&declared).await
        } else {
            self.publish(&target, &declared).await
        };
        self.open = false;
        // The session's life ends at the commit: the sessions-class slot
        // returns.
        drop(self._session_slot.take());
        drop(self.buffer_budget.take());
        outcome?;
        Ok(declared)
    }

    async fn abort(&mut self) -> Result<(), BlobError> {
        if !self.open {
            return Ok(());
        }
        self.open = false;
        self.buffer.clear();
        // The part being built dies with the abort: its reservation
        // returns, and with it the sessions-class slot.
        drop(self.buffer_budget.take());
        drop(self._session_slot.take());
        // The parts in flight are stopped AND joined before the abort
        // returns: the verdict travels only after every worker is dead,
        // and the reservation each of them carried comes back with its
        // own end.
        while let Some(mut worker) = self.pending.pop_front() {
            worker.stop().await;
        }
        // Nothing ever materialized: there is also nothing to abort in
        // the store. A materialized upload dies here even with
        // zero collected parts -- a journaled session's empty staging is
        // an explicit abort, and the store must hear of it.
        let Some(upload_id) = self.upload_id.take() else {
            return Ok(());
        };
        self.counters.the_aborted();
        self.client
            .abort_multipart_upload()
            .bucket(&self.config.bucket)
            .key(&self.upload_key)
            .upload_id(&upload_id)
            .send()
            .await
            .map_err(|error| S3BlobStore::unavailable("abort the upload", error))?;
        Ok(())
    }

    fn bytes_written(&self) -> u64 {
        self.written
    }

    /// What the store has: bytes in flight are not durable until
    /// the server confirms them, and what remains in the buffer has not left
    /// the process. It is the offset that the journal can declare.
    fn the_durable_offset(&self) -> u64 {
        self.written - self.buffer.len() as u64
    }

    fn the_digest(&self) -> ContentDigest {
        ContentDigest::sha256(hex_of(&self.hasher.clone().finalize()))
    }

    fn the_staging_path(&self) -> Option<&std::path::Path> {
        None
    }

    /// The journal handle: the upload's key and its id, joined by a zero
    /// that neither of the two can carry. `None` while the upload never
    /// materialized: nothing durable exists, and a journal that
    /// needs durability asks [`BlobWriteSession::the_durable_handle`],
    /// which materializes it.
    fn the_staging_handle(&self) -> Option<String> {
        self.upload_id
            .as_ref()
            .map(|id| format!("{}\u{0}{}", self.upload_key, id))
    }

    /// The handle the journal persists, materializing the upload first
    /// when it is still lazy.
    ///
    /// A journal that takes ownership of a session needs the handle to
    /// name a REAL upload: another replica resumes by it, and a handle
    /// without an upload behind it is a resume that redoes the upload
    /// from zero. A journal that journals forces the materialization
    /// here -- the create is the only object-store call the durable
    /// open spends, and it is paid exactly once, when the session
    /// becomes the authority's. A store that cannot materialize has
    /// nothing durable to journal: `None`, and the session stays local
    /// (its Drop aborts whatever exists).
    async fn the_durable_handle(&mut self) -> Option<String> {
        if self.upload_id.is_none() {
            self.ensure_upload().await.ok()?;
        }
        self.the_staging_handle()
    }

    /// A cold-reopened multipart has not seen its parts again: its
    /// local hasher is partial, and the commit has to check the bytes
    /// against the store.
    fn the_digest_covers_all(&self) -> bool {
        self.covers_all
    }

    /// Releases the handle **only if nothing remains in the buffer**.
    ///
    /// The multipart has no intermediate staging to which the buffer's bytes
    /// can return: releasing with bytes inside would lose them, and
    /// the journal's authority did not declare them. With an empty buffer and
    /// the in-flight parts already collected by `flush_durable`, releasing is
    /// closing without aborting: the multipart stays alive and the next `PATCH`
    /// resumes it by its handle, here or on another replica.
    fn detach(&mut self) -> Result<(), BlobError> {
        if !self.buffer.is_empty() {
            return Err(BlobError::Unavailable(
                "a multipart session with bytes in the buffer does not release its writer"
                    .to_owned(),
            ));
        }
        self.open = false;
        // The writer is released, not waited for: the workers in flight
        // are asked to stop, and the reservation each of them carried
        // comes back when the runtime collects the task.
        self.pending.clear();
        Ok(())
    }

    /// The journal takes ownership of the multipart: the Drop no longer aborts it.
    ///
    /// A released handle or a process that dies does NOT abort another
    /// replica's upload; its destination is decided by the authority: commit, explicit
    /// abort or sweep. The resume checks against `ListParts` that
    /// the store has exactly the bytes that the authority declares
    /// and redoing the upload is the only path if a duplicated part put
    /// the staging ahead of the journal. It is never published ahead
    /// of the authority.
    fn mark_durable(&mut self) {
        self.durable = true;
    }

    /// Collects the in-flight parts and declares the durable offset.
    ///
    /// What the server confirmed is durable; what remains in the
    /// buffer does not leave the process, and the client resends it against the
    /// `Range` that the authority declares.
    async fn flush_durable(&mut self) -> Result<u64, BlobError> {
        while let Some(worker) = self.pending.pop_front() {
            self.collect_a_part(worker, self.config.the_part_timeout)
                .await?;
        }
        Ok(self.written - self.buffer.len() as u64)
    }
}

impl Drop for S3BlobWriteSession {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        // The session was abandoned without committing or aborting: the staging
        // cannot outlive whoever opened it. The abort goes to the current
        // runtime; if there is no runtime, the bucket lifecycle (or the
        // staging lifecycle policy) collects it.
        self.open = false;
        // The workers in flight are asked to stop. The drop cannot wait
        // for them -- it is synchronous -- but it does not need to: the
        // reservation each worker carried lives inside the work, so it
        // comes back when the runtime collects the task, and never
        // before the work is really over.
        self.pending.clear();
        // With a journal, the multipart's destination is decided by the authority:
        // a local handle that dies (evicted cache, replica that continues)
        // does NOT abort another replica's upload.
        if self.durable {
            return;
        }
        // A session whose upload never materialized leaves nothing behind:
        // there is no upload to abort.
        let Some(upload_id) = self.upload_id.take() else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let client = self.client.clone();
            let bucket = self.config.bucket.clone();
            let key = self.upload_key.clone();
            let counters = Arc::clone(&self.counters);
            handle.spawn(async move {
                counters.the_aborted();
                let _ = client
                    .abort_multipart_upload()
                    .bucket(&bucket)
                    .key(&key)
                    .upload_id(&upload_id)
                    .send()
                    .await;
            });
        }
    }
}

/// The hexadecimal of the bytes.
pub(crate) fn hex_of(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// The offline unit coverage of the part reservation under refusal:
/// the seam lives in the session's own flush,
/// and the LocalStack suites only see it from afar -- here it is
/// exercised with deterministic counters and no network at all.
#[cfg(test)]
mod hsp403_flush_part_reservation_tests {
    use super::*;
    use crate::budget::{BytesGuard, SessionGuard, TransferBudget};
    use std::sync::{Arc, Mutex};

    /// A counting budget with a hard byte cap: what it admits is counted,
    /// what it refuses is counted too, and every guard's death gives the
    /// bytes back. The seam the store speaks, with counters.
    #[derive(Clone)]
    struct CountingBudget {
        state: Arc<Mutex<CountingState>>,
        cap: usize,
    }

    #[derive(Default)]
    struct CountingState {
        held: usize,
        refused: usize,
    }

    impl CountingBudget {
        fn capped(cap: usize) -> Self {
            Self {
                state: Arc::new(Mutex::new(CountingState::default())),
                cap,
            }
        }

        fn held(&self) -> usize {
            self.state
                .lock()
                .expect("the counting lock is not poisoned")
                .held
        }

        fn refused(&self) -> usize {
            self.state
                .lock()
                .expect("the counting lock is not poisoned")
                .refused
        }
    }

    struct CountedGuard {
        budget: CountingBudget,
        bytes: usize,
    }

    impl Drop for CountedGuard {
        fn drop(&mut self) {
            let mut state = self
                .budget
                .state
                .lock()
                .expect("the counting lock is not poisoned");
            state.held -= self.bytes;
        }
    }

    impl BytesGuard for CountedGuard {}

    impl TransferBudget for CountingBudget {
        fn try_open_session(&self) -> Option<Box<dyn SessionGuard>> {
            struct Noop;
            impl SessionGuard for Noop {}
            Some(Box::new(Noop))
        }

        fn try_reserve_bytes(&self, bytes: usize) -> Option<Box<dyn BytesGuard>> {
            let mut state = self
                .state
                .lock()
                .expect("the counting lock is not poisoned");
            if state.held + bytes > self.cap {
                state.refused += 1;
                return None;
            }
            state.held += bytes;
            drop(state);
            Some(Box::new(CountedGuard {
                budget: self.clone(),
                bytes,
            }))
        }
    }

    /// A session whose shape is one part of one hundred bytes, over a
    /// budget whose cap is exactly that one part: the transition from the
    /// part being built to the part flying cannot fit a second live
    /// reservation, so the next part's reservation is refused.
    fn the_session_over_a_one_part_budget(counting: &CountingBudget) -> S3BlobWriteSession {
        let client = aws_sdk_s3::Client::from_conf(
            aws_sdk_s3::config::Builder::new()
                .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
                .build(),
        );
        let config = S3BlobConfig::new("offline-bucket")
            .with_part_size(100)
            .with_max_inflight_parts(1)
            .with_budget(Arc::new(counting.clone()));
        S3BlobWriteSession {
            client,
            config,
            policy: S3Policy::new(S3Capabilities::for_profile(S3BackendProfile::Unknown), None),
            gate: Arc::new(tokio::sync::Mutex::new(())),
            counters: Arc::new(WriteRouteCounters::default()),
            read_counters: Arc::new(ReadRouteCounters::default()),
            upload_key: "staging/offline".to_owned(),
            upload_id: Some("offline-upload".to_owned()),
            route: WriteRoute::Staging,
            expected: None,
            budget: Some(Arc::new(counting.clone())),
            _session_slot: None,
            buffer_budget: counting.try_reserve_bytes(100),
            buffer: Vec::new(),
            pending: VecDeque::new(),
            completed: Vec::new(),
            part_number: 0,
            hasher: Sha256::new(),
            written: 0,
            open: true,
            // The journal owns the staging: a stray drop never touches a
            // runtime (and there is no runtime to touch).
            durable: true,
            covers_all: true,
        }
    }

    /// P2-A: the refusal of the NEXT part's reservation must leave the
    /// session exactly where it was -- the buffer bytes AND the
    /// reservation that names them. Dropping the flying part's guard in
    /// the refusal branch leaves a live buffer unreserved: the counter
    /// sinks, and a retried append would fly a part with `_budget: None`
    /// for good.
    #[tokio::test]
    async fn a_refused_next_part_reservation_keeps_the_live_buffer_counted() {
        let counting = CountingBudget::capped(100);
        let mut session = the_session_over_a_one_part_budget(&counting);
        assert_eq!(counting.held(), 100, "the part being built is reserved");

        // The append fills the part and flushes: the next part's
        // reservation is refused because the flying one is still alive.
        let error = session
            .append(&[7u8; 100])
            .await
            .expect_err("the flush is refused by the budget");
        let BlobError::Unavailable(reason) = &error else {
            panic!("the saturation is named, not silent: {error:?}");
        };
        assert!(
            reason.contains("budget"),
            "the refusal names the budget: {reason}"
        );

        // The session is whole: the live buffer keeps its reservation.
        assert_eq!(
            counting.held(),
            100,
            "the live buffer's reservation must survive the refusal"
        );
        assert!(
            session.buffer_budget.is_some(),
            "the session still holds the part being built"
        );
        assert_eq!(session.buffer.len(), 100, "the bytes came back");

        // The retried append hits the same named refusal and the counting
        // does not drift: no undercount, no leak, no phantom reservation.
        // (The chunk past the part size is dropped by the error path as it
        // has always been -- `?` propagates before `self.buffer = rest` --
        // so the restored buffer keeps the full part it had.)
        let _ = session.append(&[1u8; 1]).await;
        assert_eq!(counting.held(), 100);
        assert_eq!(counting.refused(), 2);
        assert_eq!(session.buffer.len(), 100);
        assert!(session.buffer_budget.is_some());
    }
}

/// The offline unit coverage of the increment the part being built
/// accepts: the buffer never grows past the reservation it carries,
/// whatever the caller's chunk size is, and the accounting says only
/// what the session holds. A budget whose cap is exactly one part makes
/// the flush that follows a full part refuse, and the append's state
/// after that refusal is the one under test.
#[cfg(test)]
mod hsp424_part_limits_tests {
    use super::*;

    /// The budget whose cap is exactly one part: while the first
    /// reservation lives, the next one is refused.
    #[derive(Clone)]
    struct TheOnePartBudget {
        cap: usize,
        held: Arc<std::sync::Mutex<usize>>,
    }

    impl TheOnePartBudget {
        fn with_cap(cap: usize) -> Self {
            Self {
                cap,
                held: Arc::new(std::sync::Mutex::new(0)),
            }
        }

        fn held(&self) -> usize {
            *self.held.lock().expect("the counting lock is not poisoned")
        }
    }

    struct TheCountedBytes {
        budget: TheOnePartBudget,
        bytes: usize,
    }

    impl Drop for TheCountedBytes {
        fn drop(&mut self) {
            let mut held = self
                .budget
                .held
                .lock()
                .expect("the counting lock is not poisoned");
            *held -= self.bytes;
        }
    }

    impl BytesGuard for TheCountedBytes {}

    impl TransferBudget for TheOnePartBudget {
        fn try_open_session(&self) -> Option<Box<dyn SessionGuard>> {
            struct Noop;
            impl SessionGuard for Noop {}
            Some(Box::new(Noop))
        }

        fn try_reserve_bytes(&self, bytes: usize) -> Option<Box<dyn BytesGuard>> {
            let mut held = self.held.lock().expect("the counting lock is not poisoned");
            if *held + bytes > self.cap {
                return None;
            }
            *held += bytes;
            drop(held);
            Some(Box::new(TheCountedBytes {
                budget: self.clone(),
                bytes,
            }))
        }
    }

    /// A session whose shape is one part of one hundred bytes over the
    /// one-part budget, with the upload already materialized: the flush's
    /// only live decision is the budget's, and no network is touched.
    fn the_part_sized_session(counting: &TheOnePartBudget) -> S3BlobWriteSession {
        let client = aws_sdk_s3::Client::from_conf(
            aws_sdk_s3::config::Builder::new()
                .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
                .build(),
        );
        let config = S3BlobConfig::new("offline-bucket")
            .with_part_size(100)
            .with_max_inflight_parts(1)
            .with_budget(Arc::new(counting.clone()));
        S3BlobWriteSession {
            client,
            config,
            policy: S3Policy::new(S3Capabilities::for_profile(S3BackendProfile::Unknown), None),
            gate: Arc::new(tokio::sync::Mutex::new(())),
            counters: Arc::new(WriteRouteCounters::default()),
            read_counters: Arc::new(ReadRouteCounters::default()),
            upload_key: "staging/offline".to_owned(),
            upload_id: Some("offline-upload".to_owned()),
            route: WriteRoute::Staging,
            expected: None,
            budget: Some(Arc::new(counting.clone())),
            _session_slot: None,
            buffer_budget: counting.try_reserve_bytes(100),
            buffer: Vec::new(),
            pending: VecDeque::new(),
            completed: Vec::new(),
            part_number: 0,
            hasher: Sha256::new(),
            written: 0,
            open: true,
            // The journal owns the staging: a stray drop never touches a
            // runtime (and there is no runtime to touch).
            durable: true,
            covers_all: true,
        }
    }

    /// A chunk bigger than the part arrives at a session whose budget
    /// holds exactly one part: the increment enters bounded by the
    /// reservation, the refusal is named, and what the session counts is
    /// exactly what it holds -- no byte entered the process outside the
    /// reservation, and none was counted that the session does not have.
    #[tokio::test]
    async fn an_oversized_increment_counts_exactly_what_the_session_holds() {
        let budget = TheOnePartBudget::with_cap(100);
        let mut session = the_part_sized_session(&budget);
        let chunk = [0xA5u8; 250];

        let error = session
            .append(&chunk)
            .await
            .expect_err("the next part's reservation is refused and names it");
        let BlobError::Unavailable(reason) = &error else {
            panic!("the saturation is named, not silent: {error:?}");
        };
        assert!(
            reason.contains("budget"),
            "the refusal names the budget: {reason}"
        );

        // The session holds the full part it reserved, and nothing else:
        // the head of the chunk, ready to fly once the budget allows it.
        assert_eq!(session.buffer.len(), 100, "the part being built is whole");
        assert_eq!(
            session.buffer[..],
            chunk[..100],
            "the head entered first, in order"
        );

        // The accounting is the session's truth: only the bytes it holds
        // are counted, and only they are hashed.
        assert_eq!(session.bytes_written(), 100);
        let mut hasher = Sha256::new();
        hasher.update(&chunk[..100]);
        assert_eq!(
            session.hasher.clone().finalize(),
            hasher.finalize(),
            "the digest covers exactly the bytes the session holds"
        );

        // The live reservation survived the refusal untouched.
        assert_eq!(budget.held(), 100);
        assert!(session.buffer_budget.is_some());
    }
}

/// The offline unit coverage of the write strategy itself: the
/// route decision's invariants that need no network at all -- the
/// threshold's budget bound and the lazy session's empty durability.
#[cfg(test)]
mod hsp412_write_strategy_tests {
    use super::*;

    /// The small threshold lives UNDER the budget: a threshold above the
    /// part size would let a "small" write buffer outside the
    /// reservation every session holds, and the constructor refuses it.
    #[test]
    fn a_threshold_above_the_part_size_is_refused_at_construction() {
        let config = S3BlobConfig::new("offline-bucket")
            .with_part_size(8 * 1024 * 1024)
            .with_small_object_threshold(9 * 1024 * 1024);
        let error = S3BlobStore::new(
            aws_sdk_s3::Client::from_conf(
                aws_sdk_s3::config::Builder::new()
                    .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
                    .build(),
            ),
            config,
        )
        .expect_err("el umbral pequeno no crece fuera del presupuesto");
        assert_eq!(
            error,
            S3BlobConfigError::SmallThresholdAbovePartSize {
                given: 9 * 1024 * 1024,
                maximum: 8 * 1024 * 1024,
            }
        );
    }

    /// A lazy session hands NO handle and NO durable offset before its
    /// first part flies: nothing durable exists, so a journal that needs
    /// durability asks `the_durable_handle` (which materializes), and a
    /// local handle that dies loses nothing.
    #[tokio::test]
    async fn a_lazy_session_declares_no_durability_before_its_first_part() {
        let client = aws_sdk_s3::Client::from_conf(
            aws_sdk_s3::config::Builder::new()
                .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
                .build(),
        );
        let store = S3BlobStore::new(
            client,
            S3BlobConfig::new("offline-bucket").with_profile(S3BackendProfile::Unknown),
        )
        .expect("el almacen abre sin red");
        let limits = store.the_write_route_limits();
        assert_eq!(
            limits.small_object_threshold, SMALL_OBJECT_THRESHOLD,
            "el umbral por defecto es el declarado"
        );
        assert_eq!(
            limits.the_memory_per_session,
            8 * 1024 * 1024 * 4,
            "el techo de memoria por sesion es part_size * max_inflight"
        );
        let session = store
            .begin()
            .await
            .expect("abrir la sesion no toca el almacen");
        assert!(
            session.the_staging_handle().is_none(),
            "un upload que nunca materializo no entrega handle"
        );
        assert_eq!(
            session.the_durable_offset(),
            0,
            "todo lo escrito esta en el buffer: nada es durable"
        );
        // And the snapshot of a store whose sessions never flew: the
        // OBJECT-STORE operations are zeros -- the route witness starts
        // honest --, and the hasher ledger counts exactly
        // the session's own hasher, the single owner.
        // Nobody crossed the publication barrier: nothing was published.
        let snapshot = store.the_write_route_snapshot();
        assert_eq!(
            snapshot.the_total_operations(),
            0,
            "una tienda sin publicaciones no gasto ninguna operacion"
        );
        assert_eq!(
            snapshot.hashers_started, 1,
            "una sesion abierta, un hasher empezado: el unico propietario"
        );
        assert_eq!(
            snapshot.gate_lock_waits, 0,
            "nadie cruzo la barrera sin publicar"
        );
    }

    /// The direct route's key is fixed at OPEN, with the digest the
    /// caller declared THEN: a commit naming ANOTHER digest is
    /// refused with `DigestMismatch` -- content-Y under key-X with the
    /// stamp of X is exactly the corruption the route exists to forbid --
    /// and the offline witness proves nothing reached the object store.
    #[tokio::test]
    async fn a_direct_session_refuses_a_commit_under_another_digest() {
        let client = aws_sdk_s3::Client::from_conf(
            aws_sdk_s3::config::Builder::new()
                .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
                .build(),
        );
        // A profile that accredits the direct route: the guard must hold
        // precisely where the route exists.
        let store = S3BlobStore::new(
            client,
            S3BlobConfig::new("offline-bucket").with_profile(S3BackendProfile::Localstack),
        )
        .expect("el almacen abre sin red");
        let opened_for = ContentDigest::sha256("aa".repeat(32));
        let content = b"content that was opened under another digest".to_vec();
        let declared = ContentDigest::of_bytes(&content);
        assert_ne!(declared, opened_for);

        let mut session = store
            .begin_declared(&opened_for)
            .await
            .expect("la sesion directa abre sin tocar el almacen");
        session.append(&content).await.expect("los bytes entran");
        let error = session
            .commit(CommitExpectation {
                digest: declared.clone(),
                length: content.len() as u64,
            })
            .await
            .expect_err("la sesion directa no publica contenido bajo otra clave");
        let hodei_hub::blob::BlobError::DigestMismatch { expected, found } = error else {
            panic!("el veredicto es DigestMismatch con los dos digests");
        };
        assert_eq!(
            expected, opened_for,
            "el veredicto nombra la clave de apertura"
        );
        assert_eq!(found, declared, "y el digest que el commit quiso publicar");

        // The offline witness: the refusal cost zero operations -- the
        // guard fires before anything flies, so nothing was published
        // anywhere. The extended witness agrees: the
        // session's own hasher is the ledger's only count, and the
        // refusal never reached the publication barrier.
        let snapshot = store.the_write_route_snapshot();
        assert_eq!(snapshot.the_total_operations(), 0);
        assert_eq!(snapshot.hashers_started, 1);
        assert_eq!(snapshot.gate_lock_waits, 0);
    }

    /// The route's limits report names the memory bounds the decision
    /// lives under: the threshold, the part shape and the ceiling.
    #[test]
    fn the_route_limits_name_the_memory_bounds_of_the_decision() {
        let config = S3BlobConfig::new("b")
            .with_part_size(5 * 1024 * 1024)
            .with_max_inflight_parts(2)
            .with_small_object_threshold(1024);
        let client = aws_sdk_s3::Client::from_conf(
            aws_sdk_s3::config::Builder::new()
                .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
                .build(),
        );
        let store = S3BlobStore::new(client, config).expect("el almacen abre");
        assert_eq!(
            store.the_write_route_limits(),
            WriteRouteLimits {
                small_object_threshold: 1024,
                part_size: 5 * 1024 * 1024,
                max_inflight_parts: 2,
                the_memory_per_session: 10 * 1024 * 1024,
            }
        );
    }
}
