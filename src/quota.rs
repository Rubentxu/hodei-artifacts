//! The quota of every account: bytes stored and uploads in flight.
//!
//! A quota is admission, not accounting after the fact: the decision is
//! taken **before** a byte is written, and it is taken once, under one
//! lock, together with the reservation of what it admits. Two uploads
//! that arrive at the same time are decided one after the other against
//! the same state, and what the first reserved the second cannot spend.
//! That is the whole race argument: there is no check-then-write window
//! because the check and the write of the ledger are the same step.
//!
//! The reservation is what makes cancellation honest. A ticket holds the
//! bytes it declared (or the ones it admitted as they streamed) until it
//! either **settles** them into stored bytes or is dropped: dropped
//! without settling is a cancelled upload, and its reservation comes
//! back. An upload that fails mid-stream, one the client hangs up, and
//! one the server refuses all leave the account exactly as it was.
//!
//! # Two guarantees, two devices
//!
//! The quota of a deployment is made of two promises with **different**
//! guarantees, and this module says which is which instead of pretending
//! they are the same:
//!
//! - The **shaping** device ([`QuotaLedger`]) is in memory: one lock
//!   makes the check and the reservation the same step, and a restart
//!   forgets it on purpose. It decides the **concurrency** of the
//!   uploads and it counts the bytes **in flight**. It is a rate-shaping
//!   device, not a billing book: a restart forgets everything, and every
//!   replica of the deployment keeps its own counters.
//! - The **authority** ([`StoredBytesAuthority`]) decides the **stored
//!   bytes** of an account. That limit is a statement about what the
//!   account may have *tomorrow*, so it needs an authority that outlives
//!   the process and that every replica shares: the graph authority is
//!   that one ([`crate::quota_dgraph`]). Only one authority may speak
//!   for the stored bytes of an account; two would be two truths.
//!
//! A deployment that promises a stored-bytes quota **without** such an
//! authority does not serve: [`the_stored_bytes_promise`] refuses it
//! before the first request, because a quota that cannot be kept must
//! not be announced. The concurrency gate needs no such ceremony: it is
//! rate shaping, it says so, and it is honest about being best-effort.
//!
//! # What stored bytes mean (HSP-497)
//!
//! `stored_bytes` counts **new physical bytes** of the shared content
//! store, attributed exactly once per content digest to the account
//! whose settlement lands first. A **logical reference** to content that
//! is already settled -- a second writer of the same digest, a retry of
//! an upload whose first attempt committed to the CAS but died before
//! settling, a mount -- adds **zero** bytes to any account and deletes
//! nothing. The identity that makes this exact is the content digest,
//! carried by [`StoredBytesAuthority::consume_content`]: the durable
//! authority writes a receipt keyed by digest in the same transaction
//! as the charge, so two concurrent writers cannot both charge (the
//! loser re-reads and settles zero) and a retry after a partial failure
//! reconciles the missing charge instead of losing it forever. The
//! per-ticket receipt of [`StoredBytesAuthority::consume`] is unchanged:
//! losing the response of an already-confirmed consumption still
//! replays that same consumption exactly once.
//!
//! # One protocol, a durable intent, and the legacy transition (HSP-507)
//!
//! Every writer settles committed content through the same two calls:
//! it **declares** its intent -- (ticket, digest, length) -- on the
//! durable reservation *before* the CAS commit, and after the commit it
//! either **settles** the digest (`settle_content`, when this attempt
//! introduced the physical bytes) or **adopts** it (`adopt_content`,
//! when the CAS already held the blob before this attempt committed).
//! Adoption creates the digest receipt at zero charge: content charged
//! by the pre-HSP-507 protocol (or by any writer that never wrote the
//! receipt) is adopted exactly once instead of being charged again --
//! the explicit transition for existing charges. Adoption never charges
//! and never creates the receipt while another ticket's intent for the
//! digest still stands: the charge belongs to whoever introduced the
//! bytes (their `settle_content`) or, once that intent expires, to the
//! reconciler completing it -- so two live adopters of a legacy digest
//! cannot charge a second time for bytes already paid for. A crash
//! between the CAS commit and the settlement therefore still
//! reconciles to exactly one charge, landed by the introducer's
//! settlement or by the reconciler's completion, whichever comes
//! first. The reconciler completes an expired intent without any
//! new upload: the caller checks the CAS for the declared digest and
//! either completes the intent's charge or releases its reservation.
//! A first request that fails before the CAS commit leaves no servable
//! reference and no charge; orphaned CAS bytes are never deleted as a
//! blind compensation, because the same digest may be referenced
//! elsewhere by the time anyone looks.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;

/// What one account may do, decided by the deployment.
///
/// `None` means the deployment did not say, and not saying is not the
/// same as zero: an unlimited account is the honest default of a service
/// that never advertised quotas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaLimits {
    /// The most bytes this account may have stored.
    pub max_stored_bytes_per_account: Option<u64>,
    /// The most uploads of this account that may be in flight at once.
    ///
    /// An in-flight upload is either streaming or an open chunked
    /// session: exactly the state that costs staging and a live ticket.
    pub max_concurrent_uploads_per_account: Option<usize>,
    /// What `Retry-After` says when the concurrency gate refuses.
    ///
    /// The client is not doing anything wrong; it is doing too much at
    /// once. The only honest answer carries a hint of when to come back.
    pub retry_after_secs: u64,
}

impl Default for QuotaLimits {
    fn default() -> Self {
        Self {
            max_stored_bytes_per_account: None,
            max_concurrent_uploads_per_account: None,
            retry_after_secs: 1,
        }
    }
}

/// Why the ledger refused, in the two languages the client needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuotaRefusal {
    /// The bytes would take the account past its stored limit: the
    /// client must send less, and sending it again later changes
    /// nothing. `413`.
    StorageOver { retry_after_secs: u64 },
    /// The account already has as many uploads in flight as it may:
    /// the same bytes are fine a moment later. `429` with
    /// `Retry-After`.
    UploadsSaturated { retry_after_secs: u64 },
}

impl std::fmt::Display for QuotaRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StorageOver { .. } => {
                formatter.write_str("the upload would take the account past its stored limit")
            }
            Self::UploadsSaturated { .. } => {
                formatter.write_str("the account already has as many uploads in flight as it may")
            }
        }
    }
}

impl std::error::Error for QuotaRefusal {}

/// Why the authority of the stored bytes could not answer.
///
/// The refusal of the quota is one thing (a `413` or a `429`); the
/// authority being unreachable is another (a `503`): the deployment does
/// not know whether the account may store the bytes, and it says so
/// instead of guessing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QuotaAuthorityFailure {
    /// The quota refused the upload.
    #[error("the quota refused the upload: {0}")]
    Refused(#[from] QuotaRefusal),
    /// The authority could not answer.
    #[error("the quota authority is not available: {0}")]
    Unavailable(String),
}

/// The verdict of an admission.
///
/// Two answers, and the difference matters: a refusal is the quota's own
/// verdict (the client sent too much, or too much at once), and an
/// unavailable authority is the deployment's ignorance (nobody knows
/// whether the bytes fit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuotaAdmission {
    /// The quota refuses the upload.
    Refused(QuotaRefusal),
    /// The authority could not answer.
    Unavailable(String),
}

impl From<QuotaAuthorityFailure> for QuotaAdmission {
    fn from(failure: QuotaAuthorityFailure) -> Self {
        match failure {
            QuotaAuthorityFailure::Refused(refusal) => Self::Refused(refusal),
            QuotaAuthorityFailure::Unavailable(reason) => Self::Unavailable(reason),
        }
    }
}

impl QuotaAdmission {
    /// The refusal of the quota, when that is what happened.
    pub fn the_refusal(&self) -> Option<&QuotaRefusal> {
        match self {
            Self::Refused(refusal) => Some(refusal),
            Self::Unavailable(_) => None,
        }
    }
}

/// The transition a declared content intent stands for (HSP-586): the
/// writer declares, before the CAS commit, whether this attempt
/// **introduces** the physical bytes (`Settle` -- its settlement, or
/// the reconciler completing its expired intent, owes the charge) or
/// **adopts** bytes the CAS already held before this attempt
/// (`Adopt` -- the charge, if any, belongs to whoever introduced
/// them, or to a legacy charge the previous protocol landed without
/// a digest receipt). Persisting the kind on the reservation is what
/// lets the reconciler answer a crashed adopter at zero instead of
/// charging the already-imputed bytes a second time. An intent
/// declared before this kind was persisted carries none; completion
/// reads that absence as `Settle`, the previous protocol's behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentTransition {
    /// This attempt introduces the bytes: the charge is owed once.
    Settle,
    /// The CAS already held the bytes before this attempt: no charge
    /// is ever owed by this reservation.
    Adopt,
}

impl ContentTransition {
    /// The persisted form of the transition.
    pub fn as_str(&self) -> &'static str {
        match self {
            ContentTransition::Settle => "settle",
            ContentTransition::Adopt => "adopt",
        }
    }

    /// The transition a persisted value names. **Absent** reads as
    /// `Settle` (the pre-HSP-586 behaviour, kept for reservations
    /// declared before the predicate existed -- the accepted
    /// mixed-deployment window). A **present but unknown** value is
    /// corruption, never a guess: it returns the offending value so
    /// the caller fails closed with an explicit quota authority
    /// error instead of imputing bytes by default (HSP-586 review).
    pub fn from_persisted(value: Option<&str>) -> Result<Self, String> {
        match value {
            None | Some("settle") => Ok(ContentTransition::Settle),
            Some("adopt") => Ok(ContentTransition::Adopt),
            Some(unknown) => Err(unknown.to_owned()),
        }
    }
}

/// The authority that arbitrates the stored bytes of the accounts.
///
/// The in-memory ledger is a rate-shaping device: it decides the
/// concurrency and it counts the bytes in flight, and a restart forgets
/// it. The stored bytes of an account are a promise, and a promise needs
/// an authority that outlives the process and that every replica of the
/// deployment shares: the graph authority is that one
/// ([`crate::quota_dgraph::DgraphQuotaAuthority`]).
///
/// The methods are the lifecycle of one reservation, and they are the
/// same in every implementation: **reserve** before a byte is written,
/// **pin** the bytes that stream in, **consume** the ones that land
/// (exactly once), and **release** the ones that do not.
#[async_trait]
pub trait StoredBytesAuthority: Send + Sync + std::fmt::Debug {
    /// Admits an upload and reserves what it declared, or refuses it.
    ///
    /// `declared` is the size the client said it sends; `None` is a
    /// chunked body whose size nobody promised, which is reserved with
    /// zero bytes and pinned later, chunk by chunk.
    async fn reserve(
        &self,
        account: &str,
        ticket: &str,
        declared: Option<u64>,
    ) -> Result<u64, QuotaAuthorityFailure>;

    /// Pins the bytes that streamed in onto a live reservation.
    ///
    /// The pin is where the stored limit is enforced for a body whose
    /// size was unknown: the decision is taken against the state the
    /// authority holds, not against a local guess.
    async fn pin(
        &self,
        account: &str,
        ticket: &str,
        total_so_far: u64,
    ) -> Result<(), QuotaAuthorityFailure>;

    /// Pins activity using the resumable protocol's declared idle TTL.
    /// Existing authorities retain their pin behavior; durable adapters that
    /// support resumable sessions override this to persist that exact TTL.
    async fn renew_for(
        &self,
        account: &str,
        ticket: &str,
        total_so_far: u64,
        _ttl: std::time::Duration,
    ) -> Result<(), QuotaAuthorityFailure> {
        self.pin(account, ticket, total_so_far).await
    }

    /// Settles the reservation into stored bytes, exactly once.
    ///
    /// The consumption carries its receipt: the re-delivery of the same
    /// consumption replays the committed answer and counts nothing
    /// again.
    async fn consume(
        &self,
        account: &str,
        ticket: &str,
        stored_new_bytes: u64,
    ) -> Result<(), QuotaAuthorityFailure>;

    /// Settles a reservation whose content is already committed to the
    /// shared content store, charging the content's bytes **only if
    /// this digest was never settled before** (HSP-497).
    ///
    /// `content_id` is the digest of the committed content. The durable
    /// authority records a receipt keyed by that digest in the same
    /// transaction as the charge, so exactly one settlement of a digest
    /// charges its bytes -- however many writers race for it, and
    /// whichever attempt (the original, or a retry after a crash
    /// between the CAS commit and the settlement) lands the receipt.
    /// Every later settlement of the same digest charges zero and is a
    /// logical reference to settled content.
    ///
    /// The default implementation preserves the plain [`Self::consume`]
    /// contract for authorities that hold no digest registry.
    async fn consume_content(
        &self,
        account: &str,
        ticket: &str,
        _content_id: &str,
        stored_new_bytes: u64,
    ) -> Result<(), QuotaAuthorityFailure> {
        self.consume(account, ticket, stored_new_bytes).await
    }

    /// Declares the durable intent to publish `content_id` under this
    /// reservation (HSP-507): the writer names the committed-to-be
    /// digest and its length on the ticket *before* the CAS commit, so
    /// a crash between the commit and the settlement leaves an intent
    /// the reconciler can complete -- CAS present, charge owed --
    /// without any new upload. Declaring is idempotent for the same
    /// digest and renews the reservation's lease.
    ///
    /// `transition` (HSP-586) is persisted with the intent: whether
    /// this attempt introduces the bytes or adopts content the CAS
    /// already held decides what completion may charge after a crash
    /// -- an adopter's expired intent settles at zero (creating the
    /// digest receipt unless a settler's intent still stands), never
    /// a second charge for bytes already imputed without a receipt.
    ///
    /// The default implementation is a no-op for authorities that hold
    /// no intent registry: their settlements keep the exact-once
    /// contract of [`Self::consume_content`], but nothing survives a
    /// crash for a reconciler to complete.
    async fn declare_content(
        &self,
        _account: &str,
        _ticket: &str,
        _content_id: &str,
        _length: u64,
        _transition: ContentTransition,
    ) -> Result<(), QuotaAuthorityFailure> {
        Ok(())
    }

    /// Adopts content that already stood in the CAS before this
    /// attempt committed (HSP-507): the explicit transition for charges
    /// that predate the digest receipt. The settlement creates the
    /// digest receipt at **zero** charge when no receipt stands, so
    /// content charged by an older protocol -- or by a writer that
    /// never wrote one -- is never charged again for the absence of
    /// the new receipt. While another ticket's intent for the digest
    /// still stands, adoption settles at zero **without** creating the
    /// receipt: the charge belongs to the writer that introduced the
    /// bytes (its `settle_content`) or to the reconciler completing
    /// the expired intent, so two live adopters of a legacy digest
    /// cannot land a second charge between them.
    ///
    /// The default implementation delegates to
    /// [`Self::consume_content`] for authorities that hold no digest
    /// registry; such an authority cannot tell a legacy charge from a
    /// missing one, and says so by keeping the plain contract.
    async fn adopt_content(
        &self,
        account: &str,
        ticket: &str,
        content_id: &str,
        stored_new_bytes: u64,
    ) -> Result<(), QuotaAuthorityFailure> {
        self.consume_content(account, ticket, content_id, stored_new_bytes)
            .await
    }

    /// The expired intents a reconciler still owes an answer
    /// (HSP-507): reservations whose lease died while carrying a
    /// declared content. The caller checks the CAS for each declared
    /// digest -- present means the commit landed and the charge is
    /// owed; absent means the reservation simply goes back.
    ///
    /// The default implementation answers empty for authorities that
    /// hold no intent registry.
    async fn pending_content_intents(
        &self,
    ) -> Result<Vec<PendingContent>, QuotaAuthorityFailure> {
        Ok(Vec::new())
    }

    /// Completes one expired intent whose content the CAS confirmed
    /// (HSP-507): settles the dead reservation by its declared digest
    /// -- charging the length only if no digest receipt stands yet --
    /// so CAS and ledger agree without any new upload. Answers whether
    /// the intent is resolved afterwards (settled by this call, or
    /// already settled by a racer). An intent whose lease is alive
    /// again, or whose ticket no longer carries the declared digest,
    /// is left untouched and answers `false`.
    ///
    /// The persisted transition arbitrates the charge (HSP-586): an
    /// intending **settler's** completion charges as above; an
    /// intending **adopter's** completion never charges -- it settles
    /// at zero, creating the digest receipt unless a settler's intent
    /// for the digest still stands (then it defers without a receipt,
    /// exactly as a live adoption does), so bytes imputed without a
    /// receipt are never imputed again when an adopter dies after
    /// declaring.
    ///
    /// The default implementation resolves nothing, for authorities
    /// that hold no intent registry.
    async fn complete_content_intent(
        &self,
        _intent: &PendingContent,
    ) -> Result<bool, QuotaAuthorityFailure> {
        Ok(false)
    }

    /// Releases one expired intent whose content the CAS does **not**
    /// hold (HSP-507): the commit never landed, so the room comes back
    /// and no charge is owed. An authority with an intent registry
    /// overrides this to revalidate the intent's expiry inside the
    /// release transaction -- a renewal that landed between the
    /// reconciler's snapshot and this call must leave the now-live
    /// ticket standing (and pending again under its new lease), never
    /// release it from under its renewed owner.
    ///
    /// The default implementation is the plain [`Self::release`] abort
    /// path, for authorities that hold no intent registry.
    async fn release_content_intent(
        &self,
        intent: &PendingContent,
    ) -> Result<(), QuotaAuthorityFailure> {
        self.release(&intent.account, &intent.ticket).await
    }

    /// Releases a reservation that will not land: the abort path.
    ///
    /// It is idempotent: a reservation that already settled or was
    /// already released is a constata and counts nothing twice.
    async fn release(&self, account: &str, ticket: &str) -> Result<(), QuotaAuthorityFailure>;

    /// What the account has, as the authority holds it.
    async fn observe(&self, account: &str) -> Result<QuotaUsage, QuotaAuthorityFailure>;

    /// The name of the authority, for the usage endpoint: what the
    /// deployment's durable accounting is called.
    fn the_name(&self) -> &'static str;
}

/// One expired publication intent a reconciler still owes an answer
/// (HSP-507): a dead reservation that declared the digest it was about
/// to commit. `content_id` is the digest as every writer names it;
/// `length` is the byte length the intent declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingContent {
    /// The account whose reservation carries the intent.
    pub account: String,
    /// The reservation ticket id that carries the intent.
    pub ticket: String,
    /// The declared content digest.
    pub content_id: String,
    /// The declared byte length of the content.
    pub length: u64,
}

/// What one account has, said to its owner and to nobody else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaUsage {
    pub stored_bytes: u64,
    pub in_flight_bytes: u64,
    pub active_uploads: usize,
    pub limits: QuotaLimits,
}

/// The refusal of a promise the deployment cannot keep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnkeepableQuota {
    /// The limit the deployment promised.
    pub max_stored_bytes_per_account: u64,
    /// Why it cannot be kept.
    pub reason: String,
}

/// Checks the deployment's promise about the stored bytes against the
/// authority it has.
///
/// A stored-bytes quota is a statement about what the account will have
/// tomorrow: only an authority that outlives the process and that every
/// replica of the deployment shares can keep it. A deployment that
/// promises it without one is refused **before it serves**: a quota that
/// cannot be kept must not be announced, and an announcement is what a
/// client reads as a promise.
///
/// The concurrency gate needs no such ceremony: it is rate shaping, it
/// says so, and it is honest about being best-effort.
pub fn the_stored_bytes_promise(
    max_stored_bytes_per_account: Option<u64>,
    has_durable_authority: bool,
) -> Result<(), UnkeepableQuota> {
    match (max_stored_bytes_per_account, has_durable_authority) {
        (None, _) => Ok(()),
        (Some(_), true) => Ok(()),
        (Some(max_stored_bytes_per_account), false) => Err(UnkeepableQuota {
            max_stored_bytes_per_account,
            reason: "the deployment promises a stored-bytes quota and no durable authority \
                     arbitrates it: the in-memory ledger forgets it at every restart and every \
                     replica keeps its own, so the promise cannot be kept. Declare the quota \
                     only where a durable authority arbitrates it."
                .to_string(),
        }),
    }
}

#[derive(Debug, Clone)]
struct AccountState {
    stored: u64,
    in_flight: u64,
    active: usize,
}

#[derive(Debug)]
struct Ledger {
    limits: QuotaLimits,
    accounts: HashMap<String, AccountState>,
    /// Digests already settled against this shaping device (HSP-497):
    /// the first settlement of a digest charges its bytes, every later
    /// one is a logical reference and charges zero -- the same rule the
    /// durable authority keeps, at shaping fidelity.
    settled_content: HashSet<String>,
    /// Live declared intents by digest (HSP-507), counted per ticket
    /// that declared the digest and has not settled it yet. A count
    /// above the adopting ticket's own tells adoption that another
    /// ticket's intent still stands for the digest, so adoption
    /// defers to it -- settling at zero without marking the digest
    /// settled -- instead of charging. Dropping a ticket keeps its
    /// intent on purpose -- a crash and an abort are the same drop
    /// here, and treating both as "another intent may still stand" is
    /// the shaping-fidelity reading; the durable authority arbitrates
    /// the real promise, where the standing intent's own settlement
    /// or its completion after expiry lands the charge. Settling a
    /// digest clears its intents.
    content_intents: HashMap<String, usize>,
}

/// The in-memory shaping device.
///
/// Cheap to clone the `Arc` of, and one lock guards every decision: the
/// atomicity of the quota is the atomicity of that lock. What it holds
/// is rate shaping, and only rate shaping: the concurrency gate and the
/// bytes in flight. The stored bytes of an account are the authority's
/// (`StoredBytesAuthority`), and this device never pretends to be it.
#[derive(Debug, Clone)]
pub struct QuotaLedger(Arc<Mutex<Ledger>>);

impl QuotaLedger {
    pub fn new(limits: QuotaLimits) -> Self {
        Self(Arc::new(Mutex::new(Ledger {
            limits,
            accounts: HashMap::new(),
            settled_content: HashSet::new(),
            content_intents: HashMap::new(),
        })))
    }

    /// The limits this device was built with.
    pub fn limits(&self) -> QuotaLimits {
        self.lock().limits.clone()
    }

    /// Admit an upload or refuse it, reserving what it declared.
    ///
    /// `declared` is the `Content-Length` when the client said how much
    /// it sends; `None` is a chunked body whose size nobody promised,
    /// which is admitted against the concurrency gate alone and pinned
    /// later, chunk by chunk, by [`ShapingTicket::admit`].
    pub fn begin(
        &self,
        account: &str,
        declared: Option<u64>,
    ) -> Result<ShapingTicket, QuotaRefusal> {
        let mut ledger = self.lock();
        let (max_bytes, max_uploads, retry_after_secs) = (
            ledger.limits.max_stored_bytes_per_account,
            ledger.limits.max_concurrent_uploads_per_account,
            ledger.limits.retry_after_secs,
        );
        if let Some(max) = max_uploads {
            let active = ledger
                .accounts
                .get(account)
                .is_some_and(|a| a.active >= max);
            if active {
                return Err(QuotaRefusal::UploadsSaturated { retry_after_secs });
            }
        }
        let state = ledger
            .accounts
            .entry(account.to_string())
            .or_insert(AccountState {
                stored: 0,
                in_flight: 0,
                active: 0,
            });
        if let Some(size) = declared
            && let Some(max) = max_bytes
            && state.stored + state.in_flight + size > max
        {
            return Err(QuotaRefusal::StorageOver { retry_after_secs });
        }
        state.active += 1;
        state.in_flight += declared.unwrap_or(0);
        Ok(ShapingTicket {
            ledger: QuotaLedger(Arc::clone(&self.0)),
            account: account.to_string(),
            reserved: declared.unwrap_or(0),
            settled: false,
            declared_content: None,
        })
    }

    /// What one account has. Never a view of another one.
    pub fn usage(&self, account: &str) -> QuotaUsage {
        let ledger = self.lock();
        let state = ledger
            .accounts
            .get(account)
            .cloned()
            .unwrap_or(AccountState {
                stored: 0,
                in_flight: 0,
                active: 0,
            });
        QuotaUsage {
            stored_bytes: state.stored,
            in_flight_bytes: state.in_flight,
            active_uploads: state.active,
            limits: ledger.limits.clone(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Ledger> {
        self.0.lock().expect("the quota ledger never panics")
    }
}

/// The reservation of the in-memory shaping device.
///
/// Dropping it without settling returns the reservation: cancellation,
/// interruption and refusal are the same event to the ledger.
#[derive(Debug)]
pub struct ShapingTicket {
    ledger: QuotaLedger,
    account: String,
    reserved: u64,
    settled: bool,
    /// The digest this ticket declared its intent for (HSP-507), when
    /// it declared one. Settling the digest clears the registration.
    declared_content: Option<String>,
}

impl ShapingTicket {
    /// Pin a chunk that streamed in as it arrives.
    ///
    /// Returns the bytes **not** yet pinned by a previous `admit`; the
    /// caller hands it the running total. A refusal is the end of this
    /// upload: the reservation it held goes back in the SAME step that
    /// refuses (under the same lock), so a concurrent upload that is
    /// decided a moment later never counts the bytes of an upload that
    /// has already been refused -- the handler still has to abort its
    /// staging write, and that window must not starve the others.
    pub fn admit(&mut self, total_so_far: u64) -> Result<(), QuotaRefusal> {
        let more = total_so_far.saturating_sub(self.reserved);
        if more == 0 {
            return Ok(());
        }
        let mut ledger = self.ledger.lock();
        let (max_bytes, retry_after_secs) = (
            ledger.limits.max_stored_bytes_per_account,
            ledger.limits.retry_after_secs,
        );
        let over = max_bytes.is_some_and(|max| {
            ledger
                .accounts
                .get(&self.account)
                .is_some_and(|state| state.stored + state.in_flight + more > max)
        });
        if over {
            // The reservation goes back in the SAME step that refuses
            // (under the same lock), so a concurrent upload that is
            // decided a moment later never counts the bytes of an upload
            // that has already been refused.
            self.settled = true;
            if let Some(state) = ledger.accounts.get_mut(&self.account) {
                state.in_flight = state.in_flight.saturating_sub(self.reserved);
                state.active = state.active.saturating_sub(1);
            }
            return Err(QuotaRefusal::StorageOver { retry_after_secs });
        }
        if let Some(state) = ledger.accounts.get_mut(&self.account) {
            state.in_flight += more;
        }
        self.reserved = total_so_far;
        Ok(())
    }

    /// Close the upload against the ledger: the reservation becomes
    /// stored bytes.
    ///
    /// `stored_new_bytes` is what the store gained because of this
    /// upload: content the account already had adds nothing.
    pub fn settle(&mut self, stored_new_bytes: u64) {
        if self.settled {
            return;
        }
        self.settled = true;
        let mut ledger = self.ledger.lock();
        if let Some(state) = ledger.accounts.get_mut(&self.account) {
            state.in_flight = state.in_flight.saturating_sub(self.reserved);
            state.stored = state.stored.saturating_add(stored_new_bytes);
            state.active = state.active.saturating_sub(1);
        }
    }

    /// Settles committed content by digest (HSP-497): the bytes are
    /// charged only when this digest was never settled against this
    /// device before. A second writer, or a retry of an upload that
    /// committed to the store but never settled, settles zero or the
    /// missing charge respectively -- never a second charge.
    pub fn settle_content(&mut self, content_id: &str, length: u64) {
        if self.settled {
            return;
        }
        let effective = {
            let mut ledger = self.ledger.lock();
            ledger.content_intents.remove(content_id);
            if ledger.settled_content.insert(content_id.to_string()) {
                length
            } else {
                0
            }
        };
        self.declared_content = None;
        self.settle(effective);
    }

    /// Declares this ticket's intent to publish `content_id` before
    /// the CAS commit (HSP-507), at shaping fidelity: the intent is
    /// registered against the digest until some settlement of that
    /// digest clears it. Re-declaring the same digest is a no-op.
    pub fn declare_content(&mut self, content_id: &str) {
        if self.settled || self.declared_content.as_deref() == Some(content_id) {
            return;
        }
        let mut ledger = self.ledger.lock();
        *ledger.content_intents.entry(content_id.to_string()).or_insert(0) += 1;
        self.declared_content = Some(content_id.to_string());
    }

    /// Adopts content that already stood in the store before this
    /// attempt committed (HSP-507): the digest becomes settled at zero
    /// charge -- the transition for a charge an older protocol already
    /// landed without a digest receipt -- unless another ticket's
    /// intent for the digest still stands. While one stands, adoption
    /// settles at zero and leaves the digest **unsettled**: the charge
    /// belongs to the standing intent -- its owner's settlement, or
    /// the durable reconciler completing it after expiry -- so two
    /// live adopters of a legacy digest never charge it a second time
    /// between them. Only this ticket's own declaration is withdrawn;
    /// the standing intent keeps its registration.
    pub fn adopt_content(&mut self, content_id: &str, _length: u64) {
        if self.settled {
            return;
        }
        let own = u64::from(self.declared_content.as_deref() == Some(content_id));
        let effective = {
            let mut ledger = self.ledger.lock();
            let intents = ledger.content_intents.get(content_id).copied().unwrap_or(0) as u64;
            if ledger.settled_content.contains(content_id) {
                ledger.content_intents.remove(content_id);
                0
            } else if intents > own {
                // Another ticket's intent stands: defer to it. Withdraw
                // only this ticket's declaration and mark nothing
                // settled -- the standing intent's settlement creates
                // the settled mark (and, durably, the receipt).
                if own > 0 {
                    match ledger.content_intents.get_mut(content_id) {
                        Some(count) if *count > 1 => *count -= 1,
                        Some(_) => {
                            ledger.content_intents.remove(content_id);
                        }
                        None => {}
                    }
                }
                0
            } else {
                ledger.content_intents.remove(content_id);
                ledger.settled_content.insert(content_id.to_string());
                0
            }
        };
        self.declared_content = None;
        self.settle(effective);
    }

    /// Give the reservation back: the upload did not land. A declared
    /// intent stays registered (HSP-507): this drop may be a crash
    /// after the CAS commit rather than an abort before it, and only
    /// the durable authority -- which records *when* the lease died --
    /// can tell the two apart; here, the next adoption of the digest
    /// is what answers.
    fn release(&mut self) {
        if self.settled {
            return;
        }
        self.settled = true;
        let mut ledger = self.ledger.lock();
        if let Some(state) = ledger.accounts.get_mut(&self.account) {
            state.in_flight = state.in_flight.saturating_sub(self.reserved);
            state.active = state.active.saturating_sub(1);
        }
    }
}

impl Drop for ShapingTicket {
    fn drop(&mut self) {
        self.release();
    }
}

/// The reservation of an upload in the durable authority.
#[derive(Debug, Clone)]
struct DurableReservation {
    authority: Arc<dyn StoredBytesAuthority>,
    account: String,
    ticket: String,
    session_ttl: Option<std::time::Duration>,
    release_on_drop: bool,
}

impl DurableReservation {
    async fn pin(&self, total_so_far: u64) -> Result<(), QuotaAuthorityFailure> {
        match self.session_ttl {
            Some(ttl) => {
                self.authority
                    .renew_for(&self.account, &self.ticket, total_so_far, ttl)
                    .await
            }
            None => {
                self.authority
                    .pin(&self.account, &self.ticket, total_so_far)
                    .await
            }
        }
    }

    /// Releases the reservation in the background.
    ///
    /// A destructor cannot wait, and a reservation that is not released
    /// holds the room of the account until its lease dies: the release
    /// is therefore a task, and the lease is the backstop for the case
    /// where the runtime is already gone.
    fn release_in_background(self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            if let Err(error) = self.authority.release(&self.account, &self.ticket).await {
                tracing::warn!(
                    %error,
                    account = %self.account,
                    "the durable quota reservation could not be released"
                );
            }
        });
    }
}

/// A renewal-only handle: it carries no independent counters or ownership.
/// The registry can refresh a lease while the caller holds its session lock.
#[derive(Clone)]
pub(crate) struct SessionQuotaLease(DurableReservation);

impl SessionQuotaLease {
    pub(crate) async fn renew(&self, total_so_far: u64) -> Result<(), QuotaAuthorityFailure> {
        self.0.pin(total_so_far).await
    }
}

/// The quota of a deployment: the shaping device and the authority.
///
/// The two are different guarantees and the gate says which is which:
/// the concurrency and the bytes in flight are rate shaping (in memory,
/// best-effort, forgotten by a restart), and the stored bytes are the
/// authority's promise when the deployment has one.
#[derive(Debug, Clone)]
pub struct QuotaGate {
    /// The in-memory shaping device.
    shaping: QuotaLedger,
    /// The authority of the stored bytes, when the deployment has one.
    authority: Option<Arc<dyn StoredBytesAuthority>>,
    /// The limits the deployment declared.
    limits: QuotaLimits,
}

impl QuotaGate {
    /// The gate of a deployment without a durable authority.
    ///
    /// Everything the ledger holds is rate shaping, and the deployment
    /// says so: it cannot promise a stored-bytes quota.
    pub fn shaping(limits: QuotaLimits) -> Self {
        Self {
            shaping: QuotaLedger::new(limits.clone()),
            authority: None,
            limits,
        }
    }

    /// The gate of a deployment with a durable authority.
    ///
    /// The authority is the ONE authority of the stored bytes: the
    /// in-memory counter of stored bytes is then a local observation and
    /// it does not decide anything. The concurrency gate stays in memory:
    /// it is rate shaping, and saying so is part of the promise.
    pub fn durable(limits: QuotaLimits, authority: Arc<dyn StoredBytesAuthority>) -> Self {
        let shaping = QuotaLedger::new(QuotaLimits {
            max_stored_bytes_per_account: None,
            max_concurrent_uploads_per_account: limits.max_concurrent_uploads_per_account,
            retry_after_secs: limits.retry_after_secs,
        });
        Self {
            shaping,
            authority: Some(authority),
            limits,
        }
    }

    /// The limits the deployment declared.
    pub fn limits(&self) -> QuotaLimits {
        self.limits.clone()
    }

    /// Whether the deployment has a durable authority for the stored bytes.
    pub fn has_durable_authority(&self) -> bool {
        self.authority.is_some()
    }

    /// Admits an upload or refuses it, reserving what it declared.
    ///
    /// The authority speaks first when there is one: the stored limit is
    /// its verdict and it is the verdict that counts.
    pub async fn begin(
        &self,
        account: &str,
        declared: Option<u64>,
    ) -> Result<QuotaTicket, QuotaAdmission> {
        let Some(authority) = self.authority.clone() else {
            return self
                .shaping
                .begin(account, declared)
                .map(|shaping| QuotaTicket {
                    shaping,
                    durable: None,
                })
                .map_err(QuotaAdmission::Refused);
        };
        let ticket = uuid::Uuid::new_v4().to_string();
        authority.reserve(account, &ticket, declared).await?;
        let shaping = match self.shaping.begin(account, declared) {
            Ok(shaping) => shaping,
            Err(refusal) => {
                // The authority admitted what the shaping device refuses:
                // the reservation goes back to the authority, or the
                // account would pay for an upload that never happened.
                if let Err(error) = authority.release(account, &ticket).await {
                    tracing::warn!(
                        %error,
                        account = %account,
                        "the durable quota reservation could not be released"
                    );
                }
                return Err(QuotaAdmission::Refused(refusal));
            }
        };
        Ok(QuotaTicket {
            shaping,
            durable: Some(DurableReservation {
                authority,
                account: account.to_string(),
                ticket,
                session_ttl: None,
                release_on_drop: true,
            }),
        })
    }

    /// Attaches a replica-local shaping handle to an existing durable ticket.
    /// A failed attachment must never release the reservation owned by the session.
    pub(crate) async fn resume_session(
        &self,
        account: &str,
        ticket: &str,
        offset: u64,
        ttl: std::time::Duration,
    ) -> Result<QuotaTicket, QuotaAdmission> {
        let Some(authority) = self.authority.clone() else {
            return self.begin(account, Some(offset)).await;
        };
        let shaping = self
            .shaping
            .begin(account, Some(offset))
            .map_err(QuotaAdmission::Refused)?;
        authority.renew_for(account, ticket, offset, ttl).await?;
        Ok(QuotaTicket {
            shaping,
            durable: Some(DurableReservation {
                authority,
                account: account.to_owned(),
                ticket: ticket.to_owned(),
                session_ttl: Some(ttl),
                release_on_drop: false,
            }),
        })
    }

    /// What one account has, as the shaping device sees it.
    ///
    /// This is a local observation of this process: it is not the
    /// account's stored bytes when the deployment has an authority.
    pub fn usage(&self, account: &str) -> QuotaUsage {
        self.shaping.usage(account)
    }

    /// What one account has, as the authority holds it.
    ///
    /// `Ok(None)` when the deployment has no authority: there is no
    /// durable accounting to show, and showing the shaping counter
    /// instead would be the false promise this module exists to refuse.
    /// An authority that cannot answer is an error, not an absence: the
    /// deployment does not know what the account has stored, and it says
    /// so instead of answering with a local guess.
    pub async fn durable_usage(
        &self,
        account: &str,
    ) -> Result<Option<QuotaUsage>, QuotaAuthorityFailure> {
        let Some(authority) = self.authority.as_ref() else {
            return Ok(None);
        };
        authority.observe(account).await.map(Some)
    }

    /// The name of the authority, when the deployment has one.
    pub fn the_authority_name(&self) -> Option<&'static str> {
        self.authority
            .as_ref()
            .map(|authority| authority.the_name())
    }

    /// The authority of the gate, when the deployment has one.
    pub fn the_authority(&self) -> Option<Arc<dyn StoredBytesAuthority>> {
        self.authority.clone()
    }

    /// The expired publication intents the durable authority still
    /// owes an answer (HSP-507). Empty without one: the shaping device
    /// forgets its reservations with the process, and an intent only
    /// the graph recorded can outlive the worker that declared it.
    pub async fn pending_content_intents(
        &self,
    ) -> Result<Vec<PendingContent>, QuotaAdmission> {
        let Some(authority) = self.authority.clone() else {
            return Ok(Vec::new());
        };
        authority.pending_content_intents().await.map_err(Into::into)
    }

    /// Completes one expired intent whose content the caller confirmed
    /// in the CAS (HSP-507): the dead reservation settles by its
    /// declared digest, charging only if no receipt stands. Answers
    /// whether the intent is resolved. Without a durable authority
    /// there is nothing to complete and the answer is `false`.
    pub async fn complete_content_intent(
        &self,
        intent: &PendingContent,
    ) -> Result<bool, QuotaAdmission> {
        let Some(authority) = self.authority.clone() else {
            return Ok(false);
        };
        authority
            .complete_content_intent(intent)
            .await
            .map_err(Into::into)
    }

    /// Gives back the reservation of one expired intent whose content
    /// the CAS does **not** hold (HSP-507): the commit never landed,
    /// so the room comes back and no charge is owed. The release goes
    /// through the authority's intent-aware path, which revalidates
    /// expiry inside its transaction: a renewal between the
    /// reconciler's snapshot and this call leaves the ticket alive
    /// instead of releasing it from under its owner.
    pub async fn release_content_intent(
        &self,
        intent: &PendingContent,
    ) -> Result<(), QuotaAdmission> {
        let Some(authority) = self.authority.clone() else {
            return Ok(());
        };
        authority
            .release_content_intent(intent)
            .await
            .map_err(Into::into)
    }
}

/// One admitted upload, from admission to its last byte.
///
/// It holds a local shaping reservation and, when configured, a durable
/// reservation. Request-owned tickets release both on drop. A journal-owned
/// ticket releases only local shaping on eviction; explicit close or expiry
/// decides the durable reservation's lifetime.
#[derive(Debug)]
pub struct QuotaTicket {
    /// The shaping device's reservation.
    shaping: ShapingTicket,
    /// The authority's reservation, when the deployment has one.
    durable: Option<DurableReservation>,
}

impl QuotaTicket {
    pub(crate) fn session_lease(&self) -> Option<SessionQuotaLease> {
        self.durable.clone().map(SessionQuotaLease)
    }

    pub(crate) fn durable_identity(&self) -> Option<&str> {
        self.durable
            .as_ref()
            .map(|reservation| reservation.ticket.as_str())
    }

    pub(crate) async fn renew_session(
        &mut self,
        ttl: std::time::Duration,
    ) -> Result<(), QuotaAdmission> {
        if let Some(reservation) = &mut self.durable {
            reservation
                .authority
                .renew_for(
                    &reservation.account,
                    &reservation.ticket,
                    self.shaping.reserved,
                    ttl,
                )
                .await?;
            reservation.session_ttl = Some(ttl);
        }
        Ok(())
    }

    /// The journal, not this cache handle, now owns the durable reservation.
    pub(crate) fn retain_for_session(&mut self) {
        if let Some(reservation) = &mut self.durable {
            reservation.release_on_drop = false;
        }
    }

    /// Gives the reservations back: the upload did not land.
    ///
    /// The destructor does this too, but in the background: an abort
    /// path that waits for the room to come back waits here.
    pub async fn release(&mut self) -> Result<(), QuotaAdmission> {
        self.shaping.release();
        let Some(durable) = self.durable.as_mut() else {
            return Ok(());
        };
        durable
            .authority
            .release(&durable.account, &durable.ticket)
            .await?;
        Ok(())
    }

    /// Pin a chunk that streamed in as it arrives.
    ///
    /// The authority decides whether the bytes fit; the shaping device
    /// only counts them. A refusal ends the upload: the reservation it
    /// held comes back in the SAME step that refuses.
    pub async fn admit(&mut self, total_so_far: u64) -> Result<(), QuotaAdmission> {
        self.shaping
            .admit(total_so_far)
            .map_err(QuotaAdmission::Refused)?;
        let Some(durable) = self.durable.as_mut() else {
            return Ok(());
        };
        if let Err(error) = durable.pin(total_so_far).await {
            // An unavailable journal-owned reservation remains resumable;
            // only a definitive refusal or a request-owned upload aborts it.
            let abort =
                durable.release_on_drop || matches!(&error, QuotaAuthorityFailure::Refused(_));
            if abort {
                self.shaping.release();
            }
            if abort
                && let Err(release) = durable
                    .authority
                    .release(&durable.account, &durable.ticket)
                    .await
            {
                tracing::warn!(
                    %release,
                    account = %durable.account,
                    "the durable quota reservation could not be released"
                );
            }
            return Err(error.into());
        }
        Ok(())
    }

    /// Close the upload against the ledger: the reservation becomes
    /// stored bytes.
    ///
    /// `stored_new_bytes` is what the store gained because of this
    /// upload: content the account already had adds nothing.
    pub async fn settle(&mut self, stored_new_bytes: u64) -> Result<(), QuotaAdmission> {
        if let Some(durable) = self.durable.as_mut() {
            durable
                .authority
                .consume(&durable.account, &durable.ticket, stored_new_bytes)
                .await?;
        }
        self.shaping.settle(stored_new_bytes);
        Ok(())
    }

    /// Settles committed content by its digest (HSP-497): the durable
    /// authority charges `length` only if no settlement of this digest
    /// ever landed, in its own or in a crashed attempt that a retry
    /// reconciles; any later settlement of the same digest charges
    /// zero. Callers settle after the CAS commit with the committed
    /// digest -- never with an existence guess taken before the commit,
    /// which is what let two concurrent writers both charge and a
    /// crash between commit and settle lose the charge forever.
    pub async fn settle_content(
        &mut self,
        content_id: &str,
        length: u64,
    ) -> Result<(), QuotaAdmission> {
        if let Some(durable) = self.durable.as_mut() {
            durable
                .authority
                .consume_content(&durable.account, &durable.ticket, content_id, length)
                .await?;
        }
        self.shaping.settle_content(content_id, length);
        Ok(())
    }

    /// Declares this ticket's intent to publish `content_id` *before*
    /// the CAS commit (HSP-507): the durable authority records
    /// (ticket, digest, length) on the reservation, so a crash between
    /// the commit and the settlement leaves an intent the reconciler
    /// can complete without a new upload. A refusal here ends the
    /// upload before any byte is committed.
    ///
    /// `transition` (HSP-586) says whether this attempt introduces
    /// the bytes or adopts content the CAS already held -- the same
    /// fact that later chooses [`Self::settle_content`] over
    /// [`Self::adopt_content`] -- and is persisted with the intent so
    /// the reconciler answers a crashed adopter at zero instead of
    /// re-charging bytes already imputed without a digest receipt.
    pub async fn declare_content(
        &mut self,
        content_id: &str,
        length: u64,
        transition: ContentTransition,
    ) -> Result<(), QuotaAdmission> {
        if let Some(durable) = self.durable.as_mut() {
            durable
                .authority
                .declare_content(
                    &durable.account,
                    &durable.ticket,
                    content_id,
                    length,
                    transition,
                )
                .await?;
        }
        self.shaping.declare_content(content_id);
        Ok(())
    }

    /// Adopts content that already stood in the CAS before this
    /// attempt committed (HSP-507) -- the one settlement every writer
    /// uses for pre-existing bytes. The durable authority creates the
    /// digest receipt at zero charge (the transition for a legacy
    /// charge that never wrote one); while another ticket's intent
    /// for the digest still stands, adoption settles at zero without
    /// creating the receipt, deferring the charge to that intent's
    /// owner or to the reconciler completing it after expiry.
    /// Callers settle after the CAS commit, exactly as with
    /// [`Self::settle_content`]; never delete shared content as a
    /// compensation for a failed adoption.
    pub async fn adopt_content(
        &mut self,
        content_id: &str,
        length: u64,
    ) -> Result<(), QuotaAdmission> {
        if let Some(durable) = self.durable.as_mut() {
            durable
                .authority
                .adopt_content(&durable.account, &durable.ticket, content_id, length)
                .await?;
        }
        self.shaping.adopt_content(content_id, length);
        Ok(())
    }
}

impl Drop for QuotaTicket {
    fn drop(&mut self) {
        // The shaping reservation comes back now: the in-memory device
        // forgets nothing that it can forget.
        self.shaping.release();
        // Request-owned reservations release in the background. Journal-owned
        // reservations outlive this cache handle and expire unless resumed.
        if let Some(durable) = self.durable.take()
            && durable.release_on_drop
        {
            durable.release_in_background();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AC1 — a deployment that promises a stored-bytes quota and has no
    /// durable authority is refused BEFORE it serves: a quota that
    /// cannot be kept must not be announced.
    #[test]
    fn a_stored_bytes_promise_without_an_authority_is_refused() {
        let refusal =
            the_stored_bytes_promise(Some(1000), false).expect_err("no authority, no promise");
        assert_eq!(refusal.max_stored_bytes_per_account, 1000);
        assert!(
            refusal.reason.contains("durable authority"),
            "the reason names what is missing: {}",
            refusal.reason
        );
    }

    /// AC1 — the same promise, with the authority that can keep it, is
    /// kept: the durable authority arbitrates every account.
    #[test]
    fn a_stored_bytes_promise_with_an_authority_is_kept() {
        assert!(the_stored_bytes_promise(Some(1000), true).is_ok());
    }

    /// A deployment that promises nothing needs no authority: the
    /// concurrency gate is rate shaping and it is honest about it.
    #[test]
    fn a_deployment_that_promises_nothing_needs_no_authority() {
        assert!(the_stored_bytes_promise(None, false).is_ok());
    }

    /// The gate of a deployment without an authority cannot keep the
    /// promise, and the check sees the gate the deployment really has.
    #[tokio::test]
    async fn a_gate_without_an_authority_cannot_keep_the_promise() {
        let limits = QuotaLimits {
            max_stored_bytes_per_account: Some(1000),
            ..QuotaLimits::default()
        };
        let gate = QuotaGate::shaping(limits.clone());
        assert!(!gate.has_durable_authority());
        assert!(
            the_stored_bytes_promise(
                limits.max_stored_bytes_per_account,
                gate.has_durable_authority()
            )
            .is_err(),
            "the gate that cannot keep the promise is refused"
        );
    }

    /// HSP-497 — two concurrent writers of the same digest must not
    /// double the physical charge: both committed before either
    /// settled (the old `exists`-before-commit interleaving), and the
    /// digest settlement charges the length exactly once.
    #[tokio::test]
    async fn two_writers_of_one_digest_charge_it_once() {
        let gate = QuotaGate::shaping(QuotaLimits::default());
        let mut first = gate.begin("alice", Some(100)).await.expect("admitted");
        let mut second = gate.begin("alice", Some(100)).await.expect("admitted");
        first.settle_content("digest-a", 100).await.expect("settles");
        second.settle_content("digest-a", 100).await.expect("settles");
        assert_eq!(gate.usage("alice").stored_bytes, 100);
        // A logical reference from another account charges zero too:
        // the physical bytes were already paid for, once.
        let mut other = gate.begin("bob", Some(100)).await.expect("admitted");
        other.settle_content("digest-a", 100).await.expect("settles");
        assert_eq!(gate.usage("bob").stored_bytes, 0);
        assert_eq!(gate.usage("alice").stored_bytes, 100);
    }

    /// HSP-519 — without a durable authority there is no accounting
    /// delay to measure: the settlement lands in the serving
    /// process's shaping ledger before the upload answers, so that
    /// process reads it immediately. A second shaping gate -- a
    /// second replica of a deployment that declared no stored-bytes
    /// limit, hence opened no authority -- never saw the upload and
    /// reads zero: the condition is which process answers, not time.
    #[tokio::test]
    async fn shaping_gates_as_separate_replicas_do_not_share_stored_bytes() {
        let serving = QuotaGate::shaping(QuotaLimits::default());
        let other_replica = QuotaGate::shaping(QuotaLimits::default());
        let mut ticket = serving.begin("alice", Some(100)).await.expect("admitted");
        ticket.admit(100).await.expect("pinned");
        ticket
            .settle_content("digest-a", 100)
            .await
            .expect("settles");
        assert_eq!(
            serving.usage("alice").stored_bytes,
            100,
            "the serving process counts the upload as soon as it settles"
        );
        assert_eq!(
            other_replica.usage("alice").stored_bytes,
            0,
            "a replica that never served the upload has no counter for it"
        );
        assert!(!serving.has_durable_authority());
    }

    /// HSP-497 — a crash between the CAS commit and the settlement
    /// loses nothing forever: the retry settles the same digest and
    /// lands the missing charge exactly once (the old caller pattern
    /// settled zero on the retry because the blob already existed).
    #[tokio::test]
    async fn a_retry_after_a_crash_before_settling_reconciles_the_charge() {
        let gate = QuotaGate::shaping(QuotaLimits::default());
        {
            let _crashed = gate.begin("alice", Some(100)).await.expect("admitted");
            // The CAS commit landed; the process died before settling.
        }
        let mut retry = gate.begin("alice", Some(100)).await.expect("admitted");
        retry.settle_content("digest-a", 100).await.expect("settles");
        assert_eq!(gate.usage("alice").stored_bytes, 100);
        // And a third attempt is a plain logical reference.
        let mut again = gate.begin("alice", Some(100)).await.expect("admitted");
        again.settle_content("digest-a", 100).await.expect("settles");
        assert_eq!(gate.usage("alice").stored_bytes, 100);
    }

    /// HSP-497 — settling the same ticket twice (the lost-response
    /// re-drive at ticket level) charges once, and distinct digests
    /// charge each.
    #[tokio::test]
    async fn settling_one_digest_twice_on_one_ticket_charges_once() {
        let gate = QuotaGate::shaping(QuotaLimits::default());
        let mut ticket = gate.begin("alice", Some(100)).await.expect("admitted");
        ticket.settle_content("digest-a", 100).await.expect("settles");
        ticket.settle_content("digest-a", 100).await.expect("settles");
        assert_eq!(gate.usage("alice").stored_bytes, 100);
        let mut second = gate.begin("alice", Some(40)).await.expect("admitted");
        second.settle_content("digest-b", 40).await.expect("settles");
        assert_eq!(gate.usage("alice").stored_bytes, 140);
    }

    /// HSP-586 review -- a persisted transition value is read fail-closed:
    /// absent keeps the pre-HSP-586 `Settle` reading (the accepted
    /// mixed-deployment window), the two known values read as
    /// themselves, and any other present value is an explicit error
    /// naming the corruption -- never a default imputation.
    #[test]
    fn a_persisted_transition_reads_absent_as_settle_and_unknown_as_error() {
        assert_eq!(
            ContentTransition::from_persisted(None),
            Ok(ContentTransition::Settle),
            "absent is the pre-HSP-586 ticket: settle, as before"
        );
        assert_eq!(
            ContentTransition::from_persisted(Some("settle")),
            Ok(ContentTransition::Settle)
        );
        assert_eq!(
            ContentTransition::from_persisted(Some("adopt")),
            Ok(ContentTransition::Adopt)
        );
        assert_eq!(
            ContentTransition::from_persisted(Some("charge-twice")),
            Err("charge-twice".to_owned()),
            "an unknown persisted value fails closed, naming itself"
        );
        assert_eq!(
            ContentTransition::from_persisted(Some("")),
            Err(String::new())
        );
    }

    /// HSP-507 (AC2) -- the legacy transition: content charged by the
    /// old protocol (a plain `settle`, which wrote no digest receipt)
    /// is adopted by the new writer at zero, and a later
    /// `settle_content` still charges nothing: the absence of the new
    /// receipt never re-charges an existing charge.
    #[tokio::test]
    async fn a_legacy_charge_is_adopted_not_charged_again() {
        let gate = QuotaGate::shaping(QuotaLimits::default());
        // The old writer: CAS commit, then a plain settlement by size.
        let mut legacy = gate.begin("alice", Some(100)).await.expect("admitted");
        legacy.settle(100).await.expect("settles");
        assert_eq!(gate.usage("alice").stored_bytes, 100);

        // The new writer finds the blob already in the CAS and adopts.
        let mut next = gate.begin("alice", Some(100)).await.expect("admitted");
        next.declare_content("digest-a", 100, ContentTransition::Adopt).await.expect("declares");
        next.adopt_content("digest-a", 100).await.expect("adopts");
        assert_eq!(gate.usage("alice").stored_bytes, 100, "adopted, not re-charged");

        // And the digest is settled from now on, by either call.
        let mut third = gate.begin("bob", Some(100)).await.expect("admitted");
        third.settle_content("digest-a", 100).await.expect("settles");
        assert_eq!(gate.usage("bob").stored_bytes, 0);
        assert_eq!(gate.usage("alice").stored_bytes, 100);
    }

    /// HSP-507 (AC3) -- a crash after the CAS commit but before the
    /// settlement leaves its declared intent standing. The retry
    /// adopts (the blob pre-exists) but must **defer** to the standing
    /// intent: adoption settles zero and marks nothing settled, so
    /// the charge is landed exactly once by the settlement that owns
    /// it -- durably, the introducer's own `settle_content` or the
    /// reconciler completing the expired intent; here, an explicit
    /// `settle_content` stands in for that owner.
    #[tokio::test]
    async fn adoption_after_a_crashed_intent_defers_to_the_standing_intent() {
        let gate = QuotaGate::shaping(QuotaLimits::default());
        {
            let mut crashed = gate.begin("alice", Some(100)).await.expect("admitted");
            crashed.declare_content("digest-a", 100, ContentTransition::Settle).await.expect("declares");
            // The CAS commit landed; the worker died before settling.
        }
        assert_eq!(gate.usage("alice").stored_bytes, 0, "no charge landed yet");

        let mut retry = gate.begin("alice", Some(100)).await.expect("admitted");
        retry.declare_content("digest-a", 100, ContentTransition::Adopt).await.expect("declares");
        retry.adopt_content("digest-a", 100).await.expect("adopts");
        assert_eq!(
            gate.usage("alice").stored_bytes, 0,
            "adoption defers to the standing intent instead of charging"
        );

        // The digest is still unsettled (no receipt was created), so
        // the owner's settlement lands the charge exactly once.
        let mut owner = gate.begin("alice", Some(100)).await.expect("admitted");
        owner.settle_content("digest-a", 100).await.expect("settles");
        assert_eq!(gate.usage("alice").stored_bytes, 100, "the owed charge lands once");

        let mut again = gate.begin("alice", Some(100)).await.expect("admitted");
        again.adopt_content("digest-a", 100).await.expect("adopts");
        assert_eq!(gate.usage("alice").stored_bytes, 100, "settled content stays settled");
    }

    /// HSP-507 review -- two live adopters of one legacy digest (charged
    /// by the old protocol, no settled mark) must not charge it again
    /// between them: each sees the other's intent standing and defers;
    /// the later adoption, with no intent left standing, creates the
    /// settled mark at zero. The legacy charge stands exactly once.
    #[tokio::test]
    async fn two_live_adopters_of_a_legacy_digest_do_not_recharge_it() {
        let gate = QuotaGate::shaping(QuotaLimits::default());
        let mut legacy = gate.begin("alice", Some(100)).await.expect("admitted");
        legacy.settle(100).await.expect("settles");
        assert_eq!(gate.usage("alice").stored_bytes, 100);

        let mut first = gate.begin("alice", Some(100)).await.expect("admitted");
        let mut second = gate.begin("alice", Some(100)).await.expect("admitted");
        first.declare_content("digest-a", 100, ContentTransition::Adopt).await.expect("declares");
        second.declare_content("digest-a", 100, ContentTransition::Adopt).await.expect("declares");

        first.adopt_content("digest-a", 100).await.expect("adopts");
        assert_eq!(
            gate.usage("alice").stored_bytes, 100,
            "the first adopter defers to the other's standing intent"
        );
        second.adopt_content("digest-a", 100).await.expect("adopts");
        assert_eq!(
            gate.usage("alice").stored_bytes, 100,
            "the legacy charge is never charged again"
        );

        let mut third = gate.begin("alice", Some(100)).await.expect("admitted");
        third.settle_content("digest-a", 100).await.expect("settles");
        assert_eq!(gate.usage("alice").stored_bytes, 100, "settled by the adoption at zero");
    }

    /// An authority that records which release path the gate drives, so
    /// the test below can tell the intent-aware release from the plain
    /// abort release.
    #[derive(Debug, Default)]
    struct RecordingAuthority {
        intent_releases: std::sync::atomic::AtomicUsize,
        plain_releases: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl StoredBytesAuthority for RecordingAuthority {
        async fn reserve(
            &self,
            _account: &str,
            _ticket: &str,
            declared: Option<u64>,
        ) -> Result<u64, QuotaAuthorityFailure> {
            Ok(declared.unwrap_or(0))
        }

        async fn pin(
            &self,
            _account: &str,
            _ticket: &str,
            _total_so_far: u64,
        ) -> Result<(), QuotaAuthorityFailure> {
            Ok(())
        }

        async fn consume(
            &self,
            _account: &str,
            _ticket: &str,
            _stored_new_bytes: u64,
        ) -> Result<(), QuotaAuthorityFailure> {
            Ok(())
        }

        async fn release_content_intent(
            &self,
            _intent: &PendingContent,
        ) -> Result<(), QuotaAuthorityFailure> {
            self.intent_releases
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn release(
            &self,
            _account: &str,
            _ticket: &str,
        ) -> Result<(), QuotaAuthorityFailure> {
            self.plain_releases
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn observe(&self, _account: &str) -> Result<QuotaUsage, QuotaAuthorityFailure> {
            Ok(QuotaUsage {
                stored_bytes: 0,
                in_flight_bytes: 0,
                active_uploads: 0,
                limits: QuotaLimits::default(),
            })
        }

        fn the_name(&self) -> &'static str {
            "recording"
        }
    }

    /// HSP-507 review -- `QuotaGate::release_content_intent` must drive
    /// the authority's intent-aware release (expiry revalidated inside
    /// its transaction), never the plain abort release that would kill
    /// a ticket renewed after the reconciler's snapshot.
    #[tokio::test]
    async fn releasing_an_intent_drives_the_intent_aware_release() {
        let authority = Arc::new(RecordingAuthority::default());
        let gate = QuotaGate::durable(
            QuotaLimits::default(),
            authority.clone() as Arc<dyn StoredBytesAuthority>,
        );
        let intent = PendingContent {
            account: "alice".to_string(),
            ticket: "ticket-1".to_string(),
            content_id: "digest-a".to_string(),
            length: 100,
        };
        gate.release_content_intent(&intent).await.expect("releases");
        assert_eq!(
            authority.intent_releases.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the intent-aware release ran"
        );
        assert_eq!(
            authority.plain_releases.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the plain release never ran"
        );
    }
}
