//! The durable ledger of the account quota, over the graph authority.
//!
//! The in-memory ledger of [`crate::quota`] is a rate-shaping device: one
//! lock makes the check and the reservation the same step, and a restart
//! forgets it on purpose. This module keeps the SAME semantics -- the same
//! refusal rules, the same admission-then-pin flow, the same release on
//! abort -- but the state lives in the graph authority, so the decision
//! survives a process and is arbitrated by the server, not by one lock.
//!
//! The arbitration is the G06 guard mechanism: every account's quota is
//! ONE scope (`GuardKind::Quota`, tenant, account) derived with the same
//! conflict-key derivation every writer shares, every mutation of the
//! scope advances the scope's ONE revision inside its own transaction, and
//! the advance is anchored on a create-if-absent keyed revision marker
//! that the `@upsert` index makes unique. Two writers that hold the same
//! observed revision race on the SAME marker: the server aborts the loser,
//! the loser re-reads, re-decides with the same rules and reports the
//! refusal it now deserves. Writing the counters as absolutes computed
//! from an observed revision is only safe because the transaction
//! revalidates that revision inside its own snapshot. A committed upsert
//! returns the same snapshot used by its conditional gate, so its witnesses
//! distinguish an applied mutation from a skipped one; aborts are retried
//! only after re-reading the scope.
//!
//! The lifecycle is the crash-receipt pattern: a reservation is a keyed
//! ticket with a lease; the consumption settles it and writes its receipt
//! in ONE transaction (the receipt is the idempotency of the consumption,
//! so a lost ACK replays instead of counting twice); a ticket whose lease
//! died is released by the reconciler, which returns exactly what the dead
//! worker reserved, and an explicit release is the abort path.
//!
//! # The digest receipt (HSP-497)
//!
//! Confirming content in the CAS and charging it are separate effects,
//! so a consumption that names the committed **digest** also writes a
//! receipt keyed by that digest -- under a tenant-wide content scope,
//! not under one account -- in the SAME transaction as the charge. The
//! gate requires that receipt to be absent, so exactly one settlement
//! of a digest charges its bytes: a concurrent loser aborts on the
//! receipt key, re-reads, and settles its ticket at zero; a retry after
//! a crash between the CAS commit and the settlement finds no receipt
//! and lands the missing charge; a re-delivery after a lost ACK finds
//! the per-ticket receipt first and replays. `stored` therefore counts
//! new physical bytes per digest, and a logical reference to settled
//! content -- from any account -- charges zero and deletes nothing.
//!
//! # The durable intent and adoption (HSP-507)
//!
//! A writer declares its intent -- ticket, digest, length -- on the
//! reserved ticket *before* the CAS commit
//! ([`DgraphQuotaStore::declare_content`]), so a crash between the
//! commit and the settlement leaves an expired intent the reconciler
//! can still answer: CAS present, the charge completes from the
//! intent ([`DgraphQuotaStore::complete_content_intent`]); CAS
//! absent, the reservation goes back. Content that already stood in
//! the CAS is **adopted** ([`DgraphQuotaStore::adopt_content`]): the
//! digest receipt is created at zero charge -- the transition for
//! charges the previous protocol landed without a receipt -- unless
//! another ticket's intent for the digest still stands, in which case
//! adoption settles at zero without creating the receipt and defers
//! the charge to that intent's owner or to its completion after
//! expiry. The blind release sweep never releases a ticket carrying
//! a declared content: only the CAS-aware reconciler answers those,
//! so an intention is never destroyed before it is reconciled. The
//! receipt gate arbitrates every race among settlers, adopters and
//! the reconciler, and nothing here ever deletes shared content.
//!
//! # The persisted transition (HSP-586)
//!
//! The declaration also persists **which** transition the intent
//! stands for -- `settle` when this attempt introduces the physical
//! bytes, `adopt` when the CAS already held them -- on the ticket
//! itself. Completion is where the kind decides: a settler's expired
//! intent charges as HSP-507 left it, but an adopter's expired
//! intent settles at **zero**, creating the digest receipt unless a
//! settler's intent for the same digest still stands (then it
//! defers without a receipt, exactly as a live adoption does). The
//! crossing this closes is a legacy charge (bytes imputed without a
//! digest receipt) whose adopter dies after declaring: without the
//! persisted kind, completion could not tell that intent from an
//! introducer's and charged the already-imputed bytes a second
//! time. Tickets declared before the predicate existed carry no
//! kind and complete as settlers -- the previous behaviour, kept
//! for reservations already standing at upgrade; the predicate is
//! additive, so no migration rewrites them. Two review refinements
//! harden the edges: the absence of a standing settler intent is
//! re-checked **inside** the receipt-at-zero transaction's gate, so
//! a settler declaring in the interleave aborts that receipt and
//! the completion retries and defers; and a re-declaration of the
//! same ticket and digest with a different kind rewrites the
//! persisted kind while the reservation stands (a different length
//! is an explicit error), so a resumable upload that switches from
//! settling to adopting on retry never completes under its stale
//! first declaration. A persisted kind this build does not know is
//! corruption: declaring and completing fail closed on it.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hodei_graph_client::port::{GraphMutationBlock, GraphMutationPort, GraphUpsertTransaction};
use hodei_graph_client::schema::dql_string;
use hodei_graph_client::{
    GraphClient, GraphClientError, GuardKind, GuardScope, GuardStore, Tenant,
};
use kernel::application::ports::clock::{Clock, SystemClock};
use serde_json::Value;

use crate::quota::{
    ContentTransition, PendingContent, QuotaAuthorityFailure, QuotaLimits, QuotaRefusal,
    QuotaUsage, StoredBytesAuthority,
};

/// How many attempts a quota operation may lose before giving up. Every
/// attempt re-reads and re-decides, so a burst of contenders resolves one
/// serialized round each; the bound sheds load without risking a wrong
/// admission.
const MAX_ATTEMPTS: usize = 8;

/// Base delay of the conflict backoff; it grows per conflict round.
const RETRY_BASE: Duration = Duration::from_millis(10);

/// The longest ticket or receipt identifier accepted. The identifiers
/// become parts of graph keys, so they obey the same charset a scope
/// subject does.
const MAX_ID_LEN: usize = 256;

/// The node type of one account's quota ledger.
pub const LEDGER_TYPE: &str = "HodeiQuotaLedger";
/// The node type of one upload's reservation.
pub const TICKET_TYPE: &str = "HodeiQuotaTicket";
/// The node type of one consumption's receipt.
pub const RECEIPT_TYPE: &str = "HodeiQuotaReceipt";
/// The node type of one revision's conflict anchor.
pub const TOKEN_TYPE: &str = "HodeiQuotaToken";
/// The account of the tenant-wide content scope (HSP-497): digest
/// receipts live under it so that every account's settlement of one
/// digest races on the SAME receipt key, whichever account wins.
const CONTENT_SCOPE_ACCOUNT: &str = "cas";

/// The DDL slice of this adapter: additive predicates and types, applied
/// idempotently after the versioned schema boot. It never touches a
/// predicate another slice owns.
pub const QUOTA_SCHEMA_DQL: &str = "
hodei.quota.key: string @index(exact) @upsert .
hodei.quota.tenant: string @index(exact) .
hodei.quota.account: string @index(exact) .
hodei.quota.stored: int .
hodei.quota.in_flight: int .
hodei.quota.active: int .
hodei.quota.revision: int @index(int) .
hodei.quota.updated_at: datetime .
hodei.quota.ticket.key: string @index(exact) @upsert .
hodei.quota.ticket.tenant: string @index(exact) .
hodei.quota.ticket.account: string @index(exact) .
hodei.quota.ticket.bytes: int .
hodei.quota.ticket.state: string @index(exact) .
hodei.quota.ticket.owner: string .
hodei.quota.ticket.lease_until: datetime .
hodei.quota.ticket.content: string @index(exact) .
hodei.quota.ticket.content_bytes: int .
hodei.quota.ticket.content_transition: string @index(exact) .
hodei.quota.receipt.key: string @index(exact) @upsert .
hodei.quota.receipt.tenant: string @index(exact) .
hodei.quota.receipt.account: string @index(exact) .
hodei.quota.receipt.ticket: string @index(exact) .
hodei.quota.receipt.bytes: int .
hodei.quota.receipt.at: datetime @index(year) .
hodei.quota.token.key: string @index(exact) @upsert .
type HodeiQuotaLedger {
  hodei.quota.key
  hodei.quota.tenant
  hodei.quota.account
  hodei.quota.stored
  hodei.quota.in_flight
  hodei.quota.active
  hodei.quota.revision
  hodei.quota.updated_at
}
type HodeiQuotaTicket {
  hodei.quota.ticket.key
  hodei.quota.ticket.tenant
  hodei.quota.ticket.account
  hodei.quota.ticket.bytes
  hodei.quota.ticket.state
  hodei.quota.ticket.owner
  hodei.quota.ticket.lease_until
  hodei.quota.ticket.content
  hodei.quota.ticket.content_bytes
  hodei.quota.ticket.content_transition
}
type HodeiQuotaReceipt {
  hodei.quota.receipt.key
  hodei.quota.receipt.tenant
  hodei.quota.receipt.account
  hodei.quota.receipt.ticket
  hodei.quota.receipt.bytes
  hodei.quota.receipt.at
}
type HodeiQuotaToken {
  hodei.quota.token.key
}
";

/// Why a quota admission over the graph failed. The refusals are the SAME
/// typed refusals the in-memory ledger answers with; the rest are the
/// graph's closed failures.
#[derive(Debug, thiserror::Error)]
pub enum QuotaFailure {
    /// The admission was refused, with the same meaning the in-memory
    /// ledger gives it (`413` or `429`).
    #[error(transparent)]
    Refusal(#[from] QuotaRefusal),
    /// The graph refused or could not answer.
    #[error(transparent)]
    Graph(#[from] QuotaGraphError),
}

/// Why a graph operation of the quota failed. Every variant is closed:
/// the caller knows exactly what happened and nothing was guessed.
#[derive(Debug, thiserror::Error)]
pub enum QuotaGraphError {
    /// The authority did not answer, or refused the transaction.
    #[error("the quota graph is not available: {0}")]
    Unavailable(String),
    /// The scope or an identifier is not a safe conflict key.
    #[error("the quota key '{key}' is not valid: {reason}")]
    InvalidKey {
        /// The key or identifier as received.
        key: String,
        /// Why it was rejected.
        reason: String,
    },
    /// The ticket the operation names does not exist.
    #[error("the ticket '{ticket}' does not exist in account '{account}'")]
    NoSuchTicket {
        /// The ticket id as received.
        ticket: String,
        /// The account it was asked for.
        account: String,
    },
    /// The ticket exists but is not reserved any more, so the operation
    /// that needs a reservation cannot run.
    #[error("the ticket '{ticket}' is '{state}', not reserved")]
    NotReserved {
        /// The ticket id.
        ticket: String,
        /// The state the ticket actually has.
        state: String,
    },
    /// The ticket's lease died: the worker that held it was declared
    /// dead, and a dead worker cannot pin or consume. The reconciler
    /// releases what it left.
    #[error("the lease of ticket '{ticket}' is dead, so nobody may pin or consume it")]
    LeaseDead {
        /// The ticket id whose lease died.
        ticket: String,
    },
    /// The write lost every attempt. Bounded, explicit, never silent.
    #[error(
        "the quota write on '{account}' did not commit after {attempts} attempts; \
         last failure: {last}"
    )]
    RetryExhausted {
        /// The account whose ledger was being written.
        account: String,
        /// How many attempts were made.
        attempts: usize,
        /// The last underlying failure.
        last: String,
    },
    /// The graph contradicts the ledger contract (duplicate rows for one
    /// key, a row without its counters).
    #[error("the quota state contradicts the ledger contract: {0}")]
    Corrupt(String),
}

impl QuotaGraphError {
    fn unavailable(error: impl std::fmt::Display) -> Self {
        Self::Unavailable(error.to_string())
    }
}

/// The ledger of one account, as an observation found it. An account that
/// has never been written reads as zeros at revision 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaObserved {
    /// The bytes the account has settled into the store.
    pub stored: u64,
    /// The bytes live reservations hold.
    pub in_flight: u64,
    /// The uploads with a live reservation.
    pub active: u64,
    /// The revision of the scope: every mutation advances it by one, and
    /// a write is only valid against the revision its basis observed.
    pub revision: u64,
}

impl QuotaObserved {
    /// The zeros of an account nobody has written yet.
    pub fn fresh() -> Self {
        Self {
            stored: 0,
            in_flight: 0,
            active: 0,
            revision: 0,
        }
    }
}

/// What a reservation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reserved {
    /// The bytes the reservation holds (the declared size, or zero for a
    /// chunked upload that pins later).
    pub reserved: u64,
    /// The revision of the scope the reservation stands at.
    pub revision: u64,
    /// True when the ticket already stood: the same reservation re-driven
    /// found what a previous attempt committed, and nothing was counted
    /// twice.
    pub replayed: bool,
}

/// What a consumption did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Consumed {
    /// The account's stored total after the consumption.
    pub stored: u64,
    /// The receipt id the consumption answered to.
    pub receipt: String,
    /// True when the receipt already stood: the re-delivery of the same
    /// consumption counted nothing again.
    pub replayed: bool,
}

/// The admission decision of a reservation, pure: the SAME rules the
/// in-memory ledger applies, said separately so a caller can hold a
/// decision against the revision it observed (and so a test can hold two
/// of them behind a deterministic barrier). Returns the bytes the
/// reservation would hold.
pub fn decide_reserve(
    observed: &QuotaObserved,
    limits: &QuotaLimits,
    declared: Option<u64>,
) -> Result<u64, QuotaRefusal> {
    if let Some(max) = limits.max_concurrent_uploads_per_account
        && observed.active >= max as u64
    {
        return Err(QuotaRefusal::UploadsSaturated {
            retry_after_secs: limits.retry_after_secs,
        });
    }
    if let Some(size) = declared
        && let Some(max) = limits.max_stored_bytes_per_account
        && observed
            .stored
            .saturating_add(observed.in_flight)
            .saturating_add(size)
            > max
    {
        return Err(QuotaRefusal::StorageOver {
            retry_after_secs: limits.retry_after_secs,
        });
    }
    Ok(declared.unwrap_or(0))
}

/// The admission decision of a chunk pin, pure: the same rules
/// [`crate::quota::QuotaTicket::admit`] applies. Returns the bytes the pin
/// would ADD to the ledger.
fn decide_pin(
    observed: &QuotaObserved,
    limits: &QuotaLimits,
    ticket_bytes: u64,
    total_so_far: u64,
) -> Result<u64, QuotaRefusal> {
    let more = total_so_far.saturating_sub(ticket_bytes);
    if more == 0 {
        return Ok(0);
    }
    if let Some(max) = limits.max_stored_bytes_per_account
        && observed
            .stored
            .saturating_add(observed.in_flight)
            .saturating_add(more)
            > max
    {
        return Err(QuotaRefusal::StorageOver {
            retry_after_secs: limits.retry_after_secs,
        });
    }
    Ok(more)
}

/// One ticket as a read found it.
#[derive(Debug, Clone)]
struct TicketRead {
    bytes: u64,
    state: String,
    lease_until: Option<DateTime<Utc>>,
    /// The digest this ticket declared its intent for (HSP-507), when
    /// it declared one. Tickets written by the previous protocol
    /// carry none.
    content: Option<String>,
    /// The byte length the intent declared with the digest.
    content_bytes: Option<u64>,
    /// The transition the declared intent stands for (HSP-586), as
    /// persisted: `settle` or `adopt`. Tickets declared before the
    /// predicate existed carry none and complete as settlers.
    content_transition: Option<String>,
}

/// One scope read: the ledger as the graph holds it now, plus the rows the
/// operation names. The ledger here is never the decision basis of a
/// barrier-driven write: the caller's observed revision is.
#[derive(Debug, Clone)]
struct ScopeRead {
    ledger: QuotaObserved,
    ticket: Option<TicketRead>,
    receipt_present: bool,
    /// Whether the receipt keyed by a content digest already stands
    /// (HSP-497): only read when the operation names a digest.
    digest_receipt_present: bool,
}

/// The persistent quota ledger over the graph authority. Open through
/// [`DgraphQuotaStore::open`], which runs the versioned schema boot first
/// and then this adapter's additive DDL slice.
#[derive(Debug)]
pub struct DgraphQuotaStore {
    client: Arc<GraphClient>,
    guards: GuardStore,
}

impl DgraphQuotaStore {
    /// Opens the store on a connected client. The readiness boundary is
    /// the guard store's: an incompatible server is refused before any
    /// quota write path exists.
    pub async fn open(client: Arc<GraphClient>) -> Result<Self, QuotaGraphError> {
        let guards = GuardStore::open(client.clone())
            .await
            .map_err(QuotaGraphError::unavailable)?;
        apply_quota_schema(&client).await?;
        Ok(Self { client, guards })
    }

    /// The schema boot report this store validated at open.
    pub fn boot_report(&self) -> &hodei_graph_client::schema::SchemaBootReport {
        self.guards.boot_report()
    }

    /// The conflict scope of one account's quota: the G06 derivation every
    /// writer of the scope shares, so every code path that arbitrates the
    /// same account collides on the same conflict key.
    pub fn scope_of(tenant: &Tenant, account: &str) -> Result<GuardScope, QuotaGraphError> {
        GuardScope::new(GuardKind::Quota, tenant, account).map_err(|error| {
            QuotaGraphError::InvalidKey {
                key: error.to_string(),
                reason: "the account must be a safe scope subject".to_owned(),
            }
        })
    }

    /// The ledger key of a scope: the composite conflict key.
    fn ledger_key(scope: &GuardScope) -> String {
        hodei_graph_client::guard_key(scope)
    }

    /// The graph key of one ticket.
    fn ticket_key(ledger_key: &str, ticket_id: &str) -> String {
        format!("{ledger_key}/tickets/{ticket_id}")
    }

    /// The graph key of one receipt.
    fn receipt_key(ledger_key: &str, receipt_id: &str) -> String {
        format!("{ledger_key}/receipts/{receipt_id}")
    }

    /// The graph key of the conflict anchor of one revision.
    fn token_key(ledger_key: &str, revision: u64) -> String {
        format!("{ledger_key}#{revision}")
    }

    /// Validates a ticket or receipt identifier: it becomes part of a
    /// graph key, so it obeys the scope subject's charset.
    fn validate_id(kind: &str, id: &str) -> Result<(), QuotaGraphError> {
        let valid = !id.is_empty()
            && id.len() <= MAX_ID_LEN
            && id.starts_with(|c: char| c.is_ascii_alphanumeric())
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '@'));
        if valid {
            Ok(())
        } else {
            Err(QuotaGraphError::InvalidKey {
                key: id.to_owned(),
                reason: format!(
                    "the {kind} must be non-empty alphanumeric with '-', '_', '.', ':' and '@'"
                ),
            })
        }
    }

    /// Reads one scope: the ledger, the ticket (when asked) and whether
    /// the receipt already stands, in one round trip.
    async fn read_scope(
        &self,
        ledger_key: &str,
        ticket_graph_key: Option<&str>,
        receipt_graph_key: Option<&str>,
        digest_receipt_graph_key: Option<&str>,
    ) -> Result<ScopeRead, QuotaGraphError> {
        let mut query = format!(
            "{{\n  led(func: eq(hodei.quota.key, {key})) {{ \
             hodei.quota.stored hodei.quota.in_flight hodei.quota.active hodei.quota.revision }}\n",
            key = dql_string(ledger_key),
        );
        if let Some(ticket) = ticket_graph_key {
            query.push_str(&format!(
                "  tick(func: eq(hodei.quota.ticket.key, {ticket})) {{ \
                 hodei.quota.ticket.bytes hodei.quota.ticket.state \
                 hodei.quota.ticket.lease_until hodei.quota.ticket.content \
                 hodei.quota.ticket.content_bytes \
                 hodei.quota.ticket.content_transition }}\n",
                ticket = dql_string(ticket),
            ));
        }
        if let Some(receipt) = receipt_graph_key {
            query.push_str(&format!(
                "  rec(func: eq(hodei.quota.receipt.key, {receipt})) {{ uid }}\n",
                receipt = dql_string(receipt),
            ));
        }
        if let Some(digest_receipt) = digest_receipt_graph_key {
            query.push_str(&format!(
                "  drec(func: eq(hodei.quota.receipt.key, {digest_receipt})) {{ uid }}\n",
                digest_receipt = dql_string(digest_receipt),
            ));
        }
        query.push('}');
        let response = query_json(&self.client, &query).await?;
        let ledgers = response
            .get("led")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let ledger = match ledgers.len() {
            0 => QuotaObserved::fresh(),
            1 => {
                let node = &ledgers[0];
                let stored = counter_of(node, "hodei.quota.stored").ok_or_else(|| {
                    QuotaGraphError::Corrupt("a ledger node without hodei.quota.stored".to_owned())
                })?;
                let in_flight = counter_of(node, "hodei.quota.in_flight").ok_or_else(|| {
                    QuotaGraphError::Corrupt(
                        "a ledger node without hodei.quota.in_flight".to_owned(),
                    )
                })?;
                let active = counter_of(node, "hodei.quota.active").ok_or_else(|| {
                    QuotaGraphError::Corrupt("a ledger node without hodei.quota.active".to_owned())
                })?;
                let revision = counter_of(node, "hodei.quota.revision").ok_or_else(|| {
                    QuotaGraphError::Corrupt(
                        "a ledger node without hodei.quota.revision".to_owned(),
                    )
                })?;
                QuotaObserved {
                    stored,
                    in_flight,
                    active,
                    revision,
                }
            }
            n => {
                return Err(QuotaGraphError::Corrupt(format!(
                    "{n} ledger nodes carry the key '{ledger_key}'"
                )));
            }
        };
        let ticket = match ticket_graph_key {
            None => None,
            Some(key) => {
                let nodes = response
                    .get("tick")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                match nodes.len() {
                    0 => None,
                    1 => {
                        let node = &nodes[0];
                        Some(TicketRead {
                            bytes: counter_of(node, "hodei.quota.ticket.bytes").ok_or_else(
                                || {
                                    QuotaGraphError::Corrupt(format!(
                                        "the ticket '{key}' has no bytes"
                                    ))
                                },
                            )?,
                            state: text_of(node, "hodei.quota.ticket.state").ok_or_else(|| {
                                QuotaGraphError::Corrupt(format!("the ticket '{key}' has no state"))
                            })?,
                            lease_until: node
                                .get("hodei.quota.ticket.lease_until")
                                .and_then(Value::as_str)
                                .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
                                .map(|instant| instant.with_timezone(&Utc)),
                            content: text_of(node, "hodei.quota.ticket.content"),
                            content_bytes: counter_of(node, "hodei.quota.ticket.content_bytes"),
                            content_transition: text_of(
                                node,
                                "hodei.quota.ticket.content_transition",
                            ),
                        })
                    }
                    n => {
                        return Err(QuotaGraphError::Corrupt(format!(
                            "{n} ticket nodes carry the key '{key}'"
                        )));
                    }
                }
            }
        };
        let receipt_present = match receipt_graph_key {
            None => false,
            Some(_) => response
                .get("rec")
                .and_then(Value::as_array)
                .map(|nodes| !nodes.is_empty())
                .unwrap_or(false),
        };
        let digest_receipt_present = match digest_receipt_graph_key {
            None => false,
            Some(_) => response
                .get("drec")
                .and_then(Value::as_array)
                .map(|nodes| !nodes.is_empty())
                .unwrap_or(false),
        };
        Ok(ScopeRead {
            ledger,
            ticket,
            receipt_present,
            digest_receipt_present,
        })
    }

    /// What one account's ledger says right now. An account nobody wrote
    /// reads as zeros at revision 0; two ledger rows for one key are
    /// corruption, never a merged view.
    pub async fn observe(
        &self,
        tenant: &Tenant,
        account: &str,
    ) -> Result<QuotaObserved, QuotaGraphError> {
        let scope = Self::scope_of(tenant, account)?;
        let read = self
            .read_scope(&Self::ledger_key(&scope), None, None, None)
            .await?;
        Ok(read.ledger)
    }

    /// Admits an upload or refuses it, and persists the reservation it
    /// declared: the SAME admission the in-memory ledger makes, decided
    /// against the observed revision and arbitrated by the guard.
    ///
    /// `observed` is the basis of the decision: what the caller read (or
    /// was handed) as the state of the scope. The first attempt gates on
    /// THAT revision, so two writers that hold the same basis race for
    /// real on the SAME revision marker and the server decides. A loser
    /// re-reads, re-decides with the same rules against the state that
    /// committed meanwhile, and reports the refusal it now deserves; the
    /// same ticket id re-driven finds the standing reservation and replays
    /// it instead of reserving again.
    #[allow(clippy::too_many_arguments)]
    pub async fn reserve(
        &self,
        tenant: &Tenant,
        account: &str,
        ticket_id: &str,
        observed: &QuotaObserved,
        declared: Option<u64>,
        limits: &QuotaLimits,
        lease_owner: &str,
        lease_until: DateTime<Utc>,
    ) -> Result<Reserved, QuotaFailure> {
        Self::validate_id("ticket", ticket_id)?;
        let scope = Self::scope_of(tenant, account)?;
        let ledger_key = Self::ledger_key(&scope);
        let ticket_graph_key = Self::ticket_key(&ledger_key, ticket_id);
        for attempt in 1..=MAX_ATTEMPTS {
            let read = self
                .read_scope(&ledger_key, Some(&ticket_graph_key), None, None)
                .await?;
            if let Some(ticket) = &read.ticket {
                // The reservation already stood. On the first look it is a
                // re-drive of a committed reservation; after a raced
                // attempt it is the twin that won the marker.
                return Ok(Reserved {
                    reserved: ticket.bytes,
                    revision: read.ledger.revision,
                    replayed: attempt == 1,
                });
            }
            // The decision basis: the caller's observation on the first
            // attempt (the barrier's handle), a fresh read after every
            // overtaken attempt. A refusal writes nothing.
            let basis = if attempt == 1 { observed } else { &read.ledger };
            let reserved = decide_reserve(basis, limits, declared)?;
            self.advance_scope(
                &ledger_key,
                basis,
                &read,
                &ticket_graph_key,
                None,
                None,
                ScopeAdvance::Reserve {
                    tenant: tenant.as_str(),
                    account,
                    declared: reserved,
                    lease_owner,
                    lease_until,
                },
            )
            .await?;
            // The verdict is the state AFTER the commit: the ticket stands
            // only if the transaction that created it committed.
            let after = self
                .read_scope(&ledger_key, Some(&ticket_graph_key), None, None)
                .await?;
            if let Some(ticket) = after.ticket {
                return Ok(Reserved {
                    reserved: ticket.bytes,
                    revision: after.ledger.revision,
                    replayed: false,
                });
            }
        }
        Err(QuotaGraphError::RetryExhausted {
            account: account.to_owned(),
            attempts: MAX_ATTEMPTS,
            last: "the reservation never stood".to_owned(),
        }
        .into())
    }

    /// Pins a streamed chunk onto a live reservation: the same admission
    /// [`crate::quota::QuotaTicket::admit`] makes, re-decided against the
    /// ledger at commit time. The pin renews the ticket's lease, because a
    /// body that is still streaming is a worker that is still alive.
    #[allow(clippy::too_many_arguments)]
    pub async fn pin(
        &self,
        tenant: &Tenant,
        account: &str,
        ticket_id: &str,
        total_so_far: u64,
        limits: &QuotaLimits,
        lease_until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(), QuotaFailure> {
        self.pin_timed(
            tenant,
            account,
            ticket_id,
            total_so_far,
            limits,
            false,
            || Ok((now, lease_until)),
        )
        .await
    }

    /// Explicit-time callers replay their supplied moment; production samples
    /// its clock after every read, including a retry after an omitted CAS.
    #[allow(clippy::too_many_arguments)]
    async fn pin_timed(
        &self,
        tenant: &Tenant,
        account: &str,
        ticket_id: &str,
        total_so_far: u64,
        limits: &QuotaLimits,
        session_lease: bool,
        time: impl Fn() -> Result<(DateTime<Utc>, DateTime<Utc>), QuotaGraphError> + Send + Sync,
    ) -> Result<(), QuotaFailure> {
        Self::validate_id("ticket", ticket_id)?;
        let scope = Self::scope_of(tenant, account)?;
        let ledger_key = Self::ledger_key(&scope);
        let ticket_graph_key = Self::ticket_key(&ledger_key, ticket_id);
        for _ in 0..MAX_ATTEMPTS {
            let read = self
                .read_scope(&ledger_key, Some(&ticket_graph_key), None, None)
                .await?;
            let Some(ticket) = &read.ticket else {
                return Err(QuotaGraphError::NoSuchTicket {
                    ticket: ticket_id.to_owned(),
                    account: account.to_owned(),
                }
                .into());
            };
            if ticket.state != "reserved" {
                // A pin re-drive that finds its own bytes already pinned is
                // a constata; a pin that wants NEW bytes on a settled or
                // released ticket has nothing to pin onto.
                if !session_lease && ticket.state == "settled" && total_so_far <= ticket.bytes {
                    return Ok(());
                }
                return Err(QuotaGraphError::NotReserved {
                    ticket: ticket_id.to_owned(),
                    state: ticket.state.clone(),
                }
                .into());
            }
            let (now, lease_until) = time()?;
            let current_lease =
                ticket
                    .lease_until
                    .filter(|until| *until > now)
                    .ok_or_else(|| QuotaGraphError::LeaseDead {
                        ticket: ticket_id.to_owned(),
                    })?;
            let more = decide_pin(&read.ledger, limits, ticket.bytes, total_so_far)?;
            // Accepted activity renews even a fully reserved body. A replay
            // below the declared size must not shrink its existing reservation.
            let total_so_far = total_so_far.max(ticket.bytes);
            // Binding a session replaces the request lease with the protocol's
            // configured idle TTL, including deployments with a TTL below it.
            let lease_until = if session_lease {
                lease_until
            } else {
                lease_until.max(current_lease)
            };
            if self
                .advance_scope(
                    &ledger_key,
                    &read.ledger,
                    &read,
                    &ticket_graph_key,
                    None,
                    None,
                    ScopeAdvance::Pin {
                        total_so_far,
                        more,
                        lease_until,
                    },
                )
                .await?
            {
                return Ok(());
            }
        }
        Err(QuotaGraphError::RetryExhausted {
            account: account.to_owned(),
            attempts: MAX_ATTEMPTS,
            last: "pin conflicted".into(),
        }
        .into())
    }

    /// Declares the durable intent to publish `content_id` under this
    /// reservation (HSP-507): the ticket's content predicates are
    /// written and its lease renewed in one revision of the account
    /// scope, before the writer commits anything to the CAS. A crash
    /// after that commit leaves this intent standing on an expiring
    /// ticket, which the reconciler answers without a new upload.
    /// Re-declaring the same digest, length and transition is a
    /// constata; declaring a second digest on one ticket contradicts
    /// the contract. A re-declaration of the same digest and length
    /// with a **different transition** rewrites the persisted kind
    /// while the reservation stands (HSP-586 review): a resumable
    /// upload may first declare as introducer and, on resume, find
    /// its own earlier commit already in the CAS and adopt instead --
    /// the persisted kind must follow, or completion after a crash
    /// would charge under the stale first declaration. The same
    /// digest with a **different length** is an explicit error,
    /// never a silent acceptance. A persisted transition value this
    /// build does not know is corruption and error here too: nothing
    /// is imputed or rewritten by guessing at it.
    #[allow(clippy::too_many_arguments)]
    pub async fn declare_content(
        &self,
        tenant: &Tenant,
        account: &str,
        ticket_id: &str,
        content_id: &str,
        length: u64,
        transition: ContentTransition,
        lease_until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(), QuotaGraphError> {
        Self::validate_id("ticket", ticket_id)?;
        Self::validate_id("content", content_id)?;
        let scope = Self::scope_of(tenant, account)?;
        let ledger_key = Self::ledger_key(&scope);
        let ticket_graph_key = Self::ticket_key(&ledger_key, ticket_id);
        for _ in 0..MAX_ATTEMPTS {
            let read = self
                .read_scope(&ledger_key, Some(&ticket_graph_key), None, None)
                .await?;
            let Some(ticket) = &read.ticket else {
                return Err(QuotaGraphError::NoSuchTicket {
                    ticket: ticket_id.to_owned(),
                    account: account.to_owned(),
                });
            };
            if ticket.state != "reserved" {
                return Err(QuotaGraphError::NotReserved {
                    ticket: ticket_id.to_owned(),
                    state: ticket.state.clone(),
                });
            }
            if ticket.content.as_deref() == Some(content_id) {
                // Fail closed on a persisted kind this build does
                // not know (HSP-586 review): never constata or
                // rewrite over corruption by guessing at it.
                let standing = ContentTransition::from_persisted(
                    ticket.content_transition.as_deref(),
                )
                .map_err(|unknown| {
                    QuotaGraphError::Corrupt(format!(
                        "the ticket '{ticket_id}' persists an unknown content transition '{unknown}'"
                    ))
                })?;
                if ticket.content_bytes != Some(length) {
                    return Err(QuotaGraphError::Corrupt(format!(
                        "the ticket '{ticket_id}' already declared '{content_id}' with a different length"
                    )));
                }
                if standing == transition {
                    return Ok(());
                }
                // Same digest and length, different kind: fall
                // through to the guarded Declare write below, which
                // rewrites the persisted transition (and renews the
                // lease) in one revision while the ticket stands
                // reserved -- no release, no second reservation.
            } else if ticket.content.is_some() {
                return Err(QuotaGraphError::Corrupt(format!(
                    "the ticket '{ticket_id}' already declared a different content"
                )));
            }
            if ticket.lease_until.is_none_or(|until| until <= now) {
                return Err(QuotaGraphError::LeaseDead {
                    ticket: ticket_id.to_owned(),
                });
            }
            if self
                .advance_scope(
                    &ledger_key,
                    &read.ledger,
                    &read,
                    &ticket_graph_key,
                    None,
                    None,
                    ScopeAdvance::Declare {
                        content_id,
                        length,
                        transition,
                        lease_until,
                    },
                )
                .await?
            {
                return Ok(());
            }
        }
        Err(QuotaGraphError::RetryExhausted {
            account: account.to_owned(),
            attempts: MAX_ATTEMPTS,
            last: "the intent declaration conflicted".into(),
        })
    }

    /// Settles a reservation into stored bytes and writes the receipt of
    /// the consumption in the SAME transaction: the receipt cannot exist
    /// without the counters it explains, and the counters cannot move
    /// without their receipt. The receipt is the idempotency of the
    /// consumption: the re-delivery of the same `receipt_id` replays the
    /// committed answer and counts nothing again, whoever re-delivered it
    /// and however late.
    pub async fn consume(
        &self,
        tenant: &Tenant,
        account: &str,
        ticket_id: &str,
        stored_new_bytes: u64,
        receipt_id: &str,
        now: DateTime<Utc>,
    ) -> Result<Consumed, QuotaGraphError> {
        self.consume_timed(
            tenant,
            account,
            ticket_id,
            stored_new_bytes,
            receipt_id,
            None,
            false,
            now,
        )
        .await
    }

    /// Settles a reservation by the digest of the content already
    /// committed to the CAS (HSP-497): the same transaction as
    /// [`Self::consume`], plus a receipt keyed by `digest_id` under the
    /// tenant-wide content scope, gated on its absence. The first
    /// settlement of a digest charges `stored_new_bytes`; concurrent
    /// losers and later references settle their tickets at zero, and a
    /// retry after a crash between the CAS commit and the settlement
    /// lands the charge the crashed attempt never wrote. The
    /// per-ticket receipt still replays a lost-ACK re-delivery first.
    #[allow(clippy::too_many_arguments)]
    pub async fn consume_content(
        &self,
        tenant: &Tenant,
        account: &str,
        ticket_id: &str,
        stored_new_bytes: u64,
        receipt_id: &str,
        digest_id: &str,
        now: DateTime<Utc>,
    ) -> Result<Consumed, QuotaGraphError> {
        self.consume_timed(
            tenant,
            account,
            ticket_id,
            stored_new_bytes,
            receipt_id,
            Some(digest_id),
            false,
            now,
        )
        .await
    }

    /// Adopts content that already stood in the CAS before this
    /// attempt committed (HSP-507): the same settlement as
    /// [`Self::consume_content`], except that adoption never charges.
    /// When no digest receipt stands and no other ticket's intent for
    /// the digest stands either, the receipt is created at **zero**
    /// bytes -- the explicit transition for a charge the previous
    /// protocol landed without a digest receipt, which must never be
    /// charged again for that absence. While another ticket's intent
    /// stands, adoption settles at zero **without** creating the
    /// receipt: the charge belongs to the writer that introduced the
    /// bytes (its own settlement) or to the reconciler completing the
    /// intent after expiry, so two live adopters of a legacy digest
    /// cannot land a second charge between them.
    #[allow(clippy::too_many_arguments)]
    pub async fn adopt_content(
        &self,
        tenant: &Tenant,
        account: &str,
        ticket_id: &str,
        stored_new_bytes: u64,
        receipt_id: &str,
        digest_id: &str,
        now: DateTime<Utc>,
    ) -> Result<Consumed, QuotaGraphError> {
        self.consume_timed(
            tenant,
            account,
            ticket_id,
            stored_new_bytes,
            receipt_id,
            Some(digest_id),
            true,
            now,
        )
        .await
    }

    /// Whether some *other* reserved ticket in this tenant still
    /// carries an unreconciled intent for `content_id` (HSP-507): a
    /// standing intent owns the digest's charge (its owner's
    /// settlement, or its completion after expiry), so adoption
    /// defers to it -- zero bytes, no receipt -- instead of charging.
    /// The adopting ticket's own declaration never counts.
    async fn other_intent_stands(
        &self,
        tenant: &Tenant,
        content_id: &str,
        own_ticket_key: &str,
    ) -> Result<bool, QuotaGraphError> {
        let query = format!(
            "{{ q(func: eq(hodei.quota.ticket.content, {content})) \
             @filter(eq(hodei.quota.ticket.state, \"reserved\") \
             AND eq(hodei.quota.ticket.tenant, {tenant})) \
             {{ hodei.quota.ticket.key }} }}",
            content = dql_string(content_id),
            tenant = dql_string(tenant.as_str()),
        );
        let response = query_json(&self.client, &query).await?;
        let nodes = response
            .get("q")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(nodes.iter().any(|node| {
            text_of(node, "hodei.quota.ticket.key").as_deref() != Some(own_ticket_key)
        }))
    }

    /// Whether some *other* reserved ticket in this tenant still
    /// carries a **settler's** intent for `content_id` (HSP-586): a
    /// standing settle intent owns the digest's charge (its owner's
    /// settlement, or its completion after expiry), so completing an
    /// adopter's expired intent defers to it -- zero bytes, no
    /// receipt -- instead of creating the receipt at zero and
    /// stranding the owed charge. The completing ticket's own intent
    /// never counts. An intent with no persisted transition (declared
    /// before HSP-586) reads as a settler, the previous behaviour.
    async fn other_settle_intent_stands(
        &self,
        tenant: &Tenant,
        content_id: &str,
        own_ticket_key: &str,
    ) -> Result<bool, QuotaGraphError> {
        let query = format!(
            "{{ q(func: eq(hodei.quota.ticket.content, {content})) \
             @filter(eq(hodei.quota.ticket.state, \"reserved\") \
             AND eq(hodei.quota.ticket.tenant, {tenant})) \
             {{ hodei.quota.ticket.key hodei.quota.ticket.content_transition }} }}",
            content = dql_string(content_id),
            tenant = dql_string(tenant.as_str()),
        );
        let response = query_json(&self.client, &query).await?;
        let nodes = response
            .get("q")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for node in &nodes {
            if text_of(node, "hodei.quota.ticket.key").as_deref() == Some(own_ticket_key) {
                continue;
            }
            // Fail closed (HSP-586 review): another ticket's unknown
            // persisted kind is corruption to surface, never a guess
            // at whether it owns the charge.
            let standing = ContentTransition::from_persisted(
                text_of(node, "hodei.quota.ticket.content_transition").as_deref(),
            )
            .map_err(|unknown| {
                QuotaGraphError::Corrupt(format!(
                    "a standing intent persists an unknown content transition '{unknown}'"
                ))
            })?;
            if standing == ContentTransition::Settle {
                return Ok(true);
            }
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    async fn consume_timed(
        &self,
        tenant: &Tenant,
        account: &str,
        ticket_id: &str,
        stored_new_bytes: u64,
        receipt_id: &str,
        digest_id: Option<&str>,
        adopt: bool,
        now: DateTime<Utc>,
    ) -> Result<Consumed, QuotaGraphError> {
        Self::validate_id("ticket", ticket_id)?;
        Self::validate_id("receipt", receipt_id)?;
        if let Some(digest_id) = digest_id {
            Self::validate_id("content", digest_id)?;
        }
        let scope = Self::scope_of(tenant, account)?;
        let ledger_key = Self::ledger_key(&scope);
        let ticket_graph_key = Self::ticket_key(&ledger_key, ticket_id);
        let receipt_graph_key = Self::receipt_key(&ledger_key, receipt_id);
        let digest_graph_key = match digest_id {
            Some(digest_id) => {
                let content_scope = Self::scope_of(tenant, CONTENT_SCOPE_ACCOUNT)?;
                Some(Self::receipt_key(
                    &Self::ledger_key(&content_scope),
                    digest_id,
                ))
            }
            None => None,
        };
        for attempt in 1..=MAX_ATTEMPTS {
            let read = self
                .read_scope(
                    &ledger_key,
                    Some(&ticket_graph_key),
                    Some(&receipt_graph_key),
                    digest_graph_key.as_deref(),
                )
                .await?;
            if read.receipt_present {
                return Ok(Consumed {
                    stored: read.ledger.stored,
                    receipt: receipt_id.to_owned(),
                    replayed: attempt == 1,
                });
            }
            let Some(ticket) = &read.ticket else {
                return Err(QuotaGraphError::NoSuchTicket {
                    ticket: ticket_id.to_owned(),
                    account: account.to_owned(),
                });
            };
            if ticket.state != "reserved" {
                return Err(QuotaGraphError::NotReserved {
                    ticket: ticket_id.to_owned(),
                    state: ticket.state.clone(),
                });
            }
            if ticket.lease_until.is_none_or(|until| until <= now) {
                return Err(QuotaGraphError::LeaseDead {
                    ticket: ticket_id.to_owned(),
                });
            }
            // The digest receipt arbitrates the charge (HSP-497): a
            // digest already settled -- by a concurrent writer that won
            // the receipt key, or by an earlier attempt -- makes this
            // settlement a logical reference at zero bytes. Only the
            // settlement that creates the receipt charges, and it
            // creates the receipt in this same transaction. Adoption
            // (HSP-507) shares the gate with two refinements: adoption
            // never charges; when no receipt stands and no other
            // ticket's intent stands either, the bytes predate the
            // receipt -- a legacy charge the previous protocol landed
            // without one -- so the receipt this settlement creates
            // stands at zero instead of charging twice. While another
            // ticket's intent stands, adoption settles at zero and
            // creates **no** receipt: the standing intent owns the
            // charge (its owner's settlement, or completion after
            // expiry), and creating the receipt here is what charged a
            // legacy digest a second time when two adopters raced.
            let deferring_to_intent = adopt
                && !read.digest_receipt_present
                && match digest_id {
                    Some(digest) => {
                        self.other_intent_stands(tenant, digest, &ticket_graph_key)
                            .await?
                    }
                    None => false,
                };
            let creating_digest = digest_id.is_some()
                && !read.digest_receipt_present
                && !deferring_to_intent;
            let effective_bytes = match digest_id {
                None => stored_new_bytes,
                Some(_) if read.digest_receipt_present => 0,
                Some(_) if adopt => 0,
                Some(_) => stored_new_bytes,
            };
            let stored_after = read.ledger.stored.saturating_add(effective_bytes);
            self.advance_scope(
                &ledger_key,
                &read.ledger,
                &read,
                &ticket_graph_key,
                Some(&receipt_graph_key),
                if creating_digest {
                    digest_graph_key.as_deref()
                } else {
                    None
                },
                ScopeAdvance::Consume {
                    tenant: tenant.as_str(),
                    account,
                    stored_new_bytes: effective_bytes,
                    stored_after,
                    expired_at: None,
                    content_id: None,
                    guard_no_other_settle_intent: false,
                },
            )
            .await?;
            // The verdict is the state AFTER the commit: the receipt
            // stands only if the transaction that wrote it committed.
            let after = self
                .read_scope(
                    &ledger_key,
                    Some(&ticket_graph_key),
                    Some(&receipt_graph_key),
                    digest_graph_key.as_deref(),
                )
                .await?;
            if after.receipt_present {
                return Ok(Consumed {
                    stored: after.ledger.stored,
                    receipt: receipt_id.to_owned(),
                    replayed: false,
                });
            }
        }
        Err(QuotaGraphError::RetryExhausted {
            account: account.to_owned(),
            attempts: MAX_ATTEMPTS,
            last: "the consumption never committed".to_owned(),
        })
    }

    /// Releases a reservation explicitly: the abort path, which returns
    /// exactly what the ticket held. It is a constata for a ticket that
    /// already settled or was already released, and it counts nothing
    /// twice however many times it is driven.
    pub async fn release(
        &self,
        tenant: &Tenant,
        account: &str,
        ticket_id: &str,
    ) -> Result<bool, QuotaGraphError> {
        self.release_if_expired(tenant, account, ticket_id, None)
            .await
    }

    /// Releases one expired content intent whose bytes the CAS does
    /// not hold (HSP-507), revalidating the expiry cutoff inside the
    /// release transaction: the listing that produced this intent is
    /// only a candidate set, so a renewal between the snapshot and
    /// this call leaves the ticket reserved -- alive and pending
    /// under its new lease -- instead of releasing it from under its
    /// renewed owner. Answers whether the ticket was released.
    pub async fn release_content_intent(
        &self,
        tenant: &Tenant,
        account: &str,
        ticket_id: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, QuotaGraphError> {
        self.release_if_expired(tenant, account, ticket_id, Some(now))
            .await
    }

    /// An explicit abort has no expiry condition. Reconciliation retains its
    /// original cutoff through every retry and revalidates it in the CAS.
    async fn release_if_expired(
        &self,
        tenant: &Tenant,
        account: &str,
        ticket_id: &str,
        expired_at: Option<DateTime<Utc>>,
    ) -> Result<bool, QuotaGraphError> {
        Self::validate_id("ticket", ticket_id)?;
        let scope = Self::scope_of(tenant, account)?;
        let ledger_key = Self::ledger_key(&scope);
        let ticket_graph_key = Self::ticket_key(&ledger_key, ticket_id);
        for _ in 0..MAX_ATTEMPTS {
            let read = self
                .read_scope(&ledger_key, Some(&ticket_graph_key), None, None)
                .await?;
            let Some(ticket) = &read.ticket else {
                return Ok(false);
            };
            if ticket.state != "reserved" {
                return Ok(false);
            }
            if let Some(cutoff) = expired_at {
                let until = ticket.lease_until.ok_or_else(|| {
                    QuotaGraphError::Corrupt("a reserved ticket has no valid lease".into())
                })?;
                if until > cutoff {
                    return Ok(false);
                }
            }
            if self
                .advance_scope(
                    &ledger_key,
                    &read.ledger,
                    &read,
                    &ticket_graph_key,
                    None,
                    None,
                    ScopeAdvance::Release {
                        ticket_bytes: ticket.bytes,
                        expired_at,
                    },
                )
                .await?
            {
                return Ok(true);
            }
        }
        Err(QuotaGraphError::RetryExhausted {
            account: account.to_owned(),
            attempts: MAX_ATTEMPTS,
            last: "release conflicted".into(),
        })
    }

    /// The reconciler: releases every reserved ticket whose lease died,
    /// returning what the dead workers left. A ticket that settled before
    /// its lease died is not touched -- its bytes are already stored, and
    /// releasing them would un-count real content. The cutoff is revalidated
    /// in the conditional commit, so a concurrent renewal is not released.
    ///
    /// Tickets carrying a declared content are **excluded**: their
    /// charge may already be owed (the CAS commit landed, the
    /// settlement did not), and releasing them here would destroy the
    /// intent before the CAS-aware reconciler can answer it -- the
    /// charge would be lost for good. Those tickets are answered only
    /// by completing or releasing the intent against the CAS
    /// ([`Self::pending_content_intents`]).
    /// Returns only keys actually released; authority failures and exhausted
    /// revision conflicts are explicit errors.
    pub async fn release_expired(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<String>, QuotaGraphError> {
        let query = format!(
            "{{ q(func: eq(hodei.quota.ticket.state, \"reserved\")) \
             @filter(le(hodei.quota.ticket.lease_until, {now}) \
             AND NOT has(hodei.quota.ticket.content)) \
             {{ hodei.quota.ticket.key hodei.quota.ticket.tenant hodei.quota.ticket.account }} }}",
            now = dql_string(&now.to_rfc3339()),
        );
        let response = query_json(&self.client, &query).await?;
        let nodes = response
            .get("q")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut released = Vec::new();
        for node in nodes {
            let key = text_of(&node, "hodei.quota.ticket.key").ok_or_else(|| {
                QuotaGraphError::Corrupt("an expired ticket has no key".to_owned())
            })?;
            let tenant = text_of(&node, "hodei.quota.ticket.tenant").ok_or_else(|| {
                QuotaGraphError::Corrupt(format!("the ticket '{key}' has no tenant"))
            })?;
            let account = text_of(&node, "hodei.quota.ticket.account").ok_or_else(|| {
                QuotaGraphError::Corrupt(format!("the ticket '{key}' has no account"))
            })?;
            let ticket_id = key.rsplit('/').next().unwrap_or(&key).to_owned();
            let tenant = Tenant::new(&tenant).map_err(|error| {
                QuotaGraphError::Corrupt(format!(
                    "the ticket '{key}' names an invalid tenant: {error}"
                ))
            })?;
            if self
                .release_if_expired(&tenant, &account, &ticket_id, Some(now))
                .await?
            {
                released.push(key);
            }
        }
        Ok(released)
    }

    /// The expired intents of one tenant (HSP-507): reserved tickets
    /// whose lease died while carrying a declared content. The listing
    /// is only a candidate set -- completion revalidates state, lease
    /// and declared digest inside its own transaction. Sorted by
    /// ticket key so a reconciler walks them deterministically.
    pub async fn pending_content_intents(
        &self,
        tenant: &Tenant,
        now: DateTime<Utc>,
    ) -> Result<Vec<PendingContent>, QuotaGraphError> {
        let query = format!(
            "{{ q(func: eq(hodei.quota.ticket.state, \"reserved\")) \
             @filter(has(hodei.quota.ticket.content) \
             AND le(hodei.quota.ticket.lease_until, {now}) \
             AND eq(hodei.quota.ticket.tenant, {tenant})) \
             {{ hodei.quota.ticket.key hodei.quota.ticket.account \
             hodei.quota.ticket.content hodei.quota.ticket.content_bytes }} }}",
            now = dql_string(&now.to_rfc3339()),
            tenant = dql_string(tenant.as_str()),
        );
        let response = query_json(&self.client, &query).await?;
        let nodes = response
            .get("q")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut intents = Vec::with_capacity(nodes.len());
        for node in &nodes {
            let key = text_of(node, "hodei.quota.ticket.key").ok_or_else(|| {
                QuotaGraphError::Corrupt("a pending intent has no key".to_owned())
            })?;
            let account = text_of(node, "hodei.quota.ticket.account").ok_or_else(|| {
                QuotaGraphError::Corrupt(format!("the intent '{key}' has no account"))
            })?;
            let content_id = text_of(node, "hodei.quota.ticket.content").ok_or_else(|| {
                QuotaGraphError::Corrupt(format!("the intent '{key}' has no content"))
            })?;
            let length = counter_of(node, "hodei.quota.ticket.content_bytes").ok_or_else(|| {
                QuotaGraphError::Corrupt(format!("the intent '{key}' has no content length"))
            })?;
            intents.push(PendingContent {
                account,
                ticket: key.rsplit('/').next().unwrap_or(&key).to_owned(),
                content_id,
                length,
            });
        }
        intents.sort_by(|left, right| left.ticket.cmp(&right.ticket));
        Ok(intents)
    }

    /// Completes one expired intent whose content the caller confirmed
    /// in the CAS (HSP-507): the dead reservation settles by its
    /// declared digest -- charging `length` only if no digest receipt
    /// stands yet -- in the same transaction shape as a consumption,
    /// with the expiry and the declared digest revalidated inside the
    /// gate. Answers whether the intent is resolved afterwards:
    /// settled by this call, already settled by a racer, or no longer
    /// reserved. A ticket that is alive again or no longer carries
    /// the declared digest is left untouched (`false`).
    ///
    /// The persisted transition arbitrates the charge (HSP-586): a
    /// settler's intent charges as above, but an adopter's intent --
    /// bytes already imputed, perhaps by the legacy protocol without
    /// a digest receipt -- settles at zero and never charges again.
    /// Creating the receipt at zero is withheld while another
    /// ticket's settle intent for the digest still stands, exactly
    /// as a live adoption defers: the standing settler owns the
    /// charge, and a receipt created here would strand it. An
    /// intent with no persisted transition completes as a settler's,
    /// the behaviour before HSP-586.
    #[allow(clippy::too_many_arguments)]
    pub async fn complete_content_intent(
        &self,
        tenant: &Tenant,
        account: &str,
        ticket_id: &str,
        content_id: &str,
        length: u64,
        receipt_id: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, QuotaGraphError> {
        Self::validate_id("ticket", ticket_id)?;
        Self::validate_id("receipt", receipt_id)?;
        Self::validate_id("content", content_id)?;
        let scope = Self::scope_of(tenant, account)?;
        let ledger_key = Self::ledger_key(&scope);
        let ticket_graph_key = Self::ticket_key(&ledger_key, ticket_id);
        let receipt_graph_key = Self::receipt_key(&ledger_key, receipt_id);
        let content_scope = Self::scope_of(tenant, CONTENT_SCOPE_ACCOUNT)?;
        let digest_graph_key =
            Self::receipt_key(&Self::ledger_key(&content_scope), content_id);
        for _ in 0..MAX_ATTEMPTS {
            let read = self
                .read_scope(
                    &ledger_key,
                    Some(&ticket_graph_key),
                    Some(&receipt_graph_key),
                    Some(&digest_graph_key),
                )
                .await?;
            if read.receipt_present {
                return Ok(true);
            }
            let Some(ticket) = &read.ticket else {
                return Ok(false);
            };
            if ticket.state != "reserved" {
                // Already answered -- settled or released by a racer.
                return Ok(true);
            }
            if ticket.content.as_deref() != Some(content_id) {
                return Ok(false);
            }
            if ticket.lease_until.is_none_or(|until| until > now) {
                // Alive again (or lease unreadable): not ours to settle.
                return Ok(false);
            }
            // The persisted transition arbitrates the charge
            // (HSP-586): an adopter's expired intent settles at zero
            // -- its bytes were already imputed, perhaps without a
            // digest receipt, and must never be charged again for
            // that absence. The receipt at zero is created only when
            // no settler's intent still stands; while one stands,
            // completion defers without a receipt, exactly as a live
            // adoption does, so the owed charge is not stranded. An
            // unknown persisted kind fails closed here (HSP-586
            // review): completion errors instead of imputing.
            let adopting = ContentTransition::from_persisted(
                ticket.content_transition.as_deref(),
            )
            .map_err(|unknown| {
                QuotaGraphError::Corrupt(format!(
                    "the ticket '{ticket_id}' persists an unknown content transition '{unknown}'"
                ))
            })? == ContentTransition::Adopt;
            let deferring_to_settle_intent = adopting
                && !read.digest_receipt_present
                && self
                    .other_settle_intent_stands(tenant, content_id, &ticket_graph_key)
                    .await?;
            let creating_digest = !read.digest_receipt_present && !deferring_to_settle_intent;
            // The length the ticket itself declared wins over the
            // caller's copy: the intent on the row is the authority.
            let declared_length = ticket.content_bytes.unwrap_or(length);
            let effective_bytes = if creating_digest && !adopting {
                declared_length
            } else {
                0
            };
            let stored_after = read.ledger.stored.saturating_add(effective_bytes);
            if self
                .advance_scope(
                    &ledger_key,
                    &read.ledger,
                    &read,
                    &ticket_graph_key,
                    Some(&receipt_graph_key),
                    if creating_digest {
                        Some(&digest_graph_key)
                    } else {
                        None
                    },
                    ScopeAdvance::Consume {
                        tenant: tenant.as_str(),
                        account,
                        stored_new_bytes: effective_bytes,
                        stored_after,
                        expired_at: Some(now),
                        content_id: Some(content_id),
                        // The receipt-at-zero this completion may
                        // create is guarded **inside** the
                        // transaction (HSP-586 review): the
                        // pre-check above is only a candidate set,
                        // and a settler declaring in the interleave
                        // must abort this commit so the retry
                        // defers without a receipt instead of
                        // stranding the settler's charge at zero.
                        guard_no_other_settle_intent: adopting && creating_digest,
                    },
                )
                .await?
            {
                return Ok(true);
            }
            // The gate refused (a renewal raced us): re-read and let
            // the checks above answer for the new state.
        }
        Err(QuotaGraphError::RetryExhausted {
            account: account.to_owned(),
            attempts: MAX_ATTEMPTS,
            last: "the intent completion conflicted".into(),
        })
    }

    /// Advances the scope by one revision: ONE transaction that carries
    /// the ledger's new absolutes, the operation's own row, the NEXT
    /// revision's conflict anchor (created only when absent, which is what
    /// forces two concurrent writers to abort) and the removal of the
    /// previous anchor. The `basis` is the revision the absolutes were
    /// computed from; the gate revalidates THAT revision and the row's
    /// preconditions inside the transaction's own snapshot, so an
    /// overtaken basis writes nothing and costs a retry.
    async fn advance_scope(
        &self,
        ledger_key: &str,
        basis: &QuotaObserved,
        read: &ScopeRead,
        ticket_graph_key: &str,
        receipt_graph_key: Option<&str>,
        digest_receipt_graph_key: Option<&str>,
        advance: ScopeAdvance<'_>,
    ) -> Result<bool, QuotaGraphError> {
        let current = basis.revision;
        let next = current + 1;
        let next_token = Self::token_key(ledger_key, next);
        let prev_token = Self::token_key(ledger_key, current);
        let updated_at = dql_string(&Utc::now().to_rfc3339());

        // The query: the ledger revalidated at the basis revision, the
        // ticket (created if absent, or revalidated at its precondition),
        // the anchors and the receipt when the effect carries one.
        let mut query = if current == 0 {
            format!(
                "{{\n  led as var(func: eq(hodei.quota.key, {key}))\n",
                key = dql_string(ledger_key),
            )
        } else {
            format!(
                "{{\n  led as var(func: eq(hodei.quota.key, {key})) \
                 @filter(eq(hodei.quota.revision, {current}))\n",
                key = dql_string(ledger_key),
            )
        };
        query.push_str(&format!(
            "  tick as var(func: eq(hodei.quota.ticket.key, {ticket}))",
            ticket = dql_string(ticket_graph_key),
        ));
        match advance {
            ScopeAdvance::Reserve { .. } => query.push('\n'),
            ScopeAdvance::Release {
                expired_at: Some(cutoff),
                ..
            } => {
                // The listing is only a candidate set: a renewal between the
                // read and commit must make the release condition false.
                query.push_str(&format!(
                    " @filter(eq(hodei.quota.ticket.state, \"reserved\") AND le(hodei.quota.ticket.lease_until, {}))\n",
                    dql_string(&cutoff.to_rfc3339()),
                ));
            }
            ScopeAdvance::Consume {
                expired_at: Some(cutoff),
                content_id: Some(content),
                ..
            } => {
                // Intent completion (HSP-507): the listing is only a
                // candidate -- a renewal or a re-declaration between
                // the read and the commit must make the gate false.
                query.push_str(&format!(
                    " @filter(eq(hodei.quota.ticket.state, \"reserved\") AND le(hodei.quota.ticket.lease_until, {}) AND eq(hodei.quota.ticket.content, {}))\n",
                    dql_string(&cutoff.to_rfc3339()),
                    dql_string(content),
                ));
            }
            _ => query.push_str(" @filter(eq(hodei.quota.ticket.state, \"reserved\"))\n"),
        }
        query.push_str(&format!(
            "  tok as var(func: eq(hodei.quota.token.key, {next_token}))\n",
            next_token = dql_string(&next_token),
        ));
        if current > 0 {
            query.push_str(&format!(
                "  prev as var(func: eq(hodei.quota.token.key, {prev_token}))\n",
                prev_token = dql_string(&prev_token),
            ));
        }
        if let Some(receipt) = receipt_graph_key {
            query.push_str(&format!(
                "  rec as var(func: eq(hodei.quota.receipt.key, {receipt}))\n",
                receipt = dql_string(receipt),
            ));
        }
        if let Some(digest_receipt) = digest_receipt_graph_key {
            query.push_str(&format!(
                "  drec as var(func: eq(hodei.quota.receipt.key, {digest_receipt}))\n",
                digest_receipt = dql_string(digest_receipt),
            ));
        }
        // The settle-intent guard (HSP-586 review), evaluated inside
        // this transaction's own snapshot like every receipt gate:
        // other reserved tickets in the tenant carrying a settler's
        // intent for the same content -- `settle`, or no persisted
        // transition (the pre-HSP-586 reading) -- excluding this
        // ticket itself. The gate below requires their absence, so a
        // settler declaring between the caller's pre-check and this
        // commit aborts the receipt-at-zero instead of stranding
        // the settler's charge.
        let settle_guard = matches!(
            &advance,
            ScopeAdvance::Consume {
                guard_no_other_settle_intent: true,
                content_id: Some(_),
                ..
            }
        );
        if let ScopeAdvance::Consume {
            tenant,
            content_id: Some(content),
            guard_no_other_settle_intent: true,
            ..
        } = &advance
        {
            query.push_str(&format!(
                "  sint as var(func: eq(hodei.quota.ticket.content, {content})) \
                 @filter(eq(hodei.quota.ticket.state, \"reserved\") \
                 AND eq(hodei.quota.ticket.tenant, {tenant}) \
                 AND NOT eq(hodei.quota.ticket.key, {ticket}) \
                 AND NOT eq(hodei.quota.ticket.content_transition, \"adopt\"))\n",
                content = dql_string(content),
                tenant = dql_string(tenant),
                ticket = dql_string(ticket_graph_key),
            ));
        }
        query.push_str("  check_led(func: uid(led)) { uid }\n  check_tick(func: uid(tick)) { uid }\n  check_tok(func: uid(tok)) { uid }\n");
        if receipt_graph_key.is_some() {
            query.push_str("  check_rec(func: uid(rec)) { uid }\n");
        }
        if digest_receipt_graph_key.is_some() {
            query.push_str("  check_drec(func: uid(drec)) { uid }\n");
        }
        if settle_guard {
            query.push_str("  check_sint(func: uid(sint)) { uid }\n");
        }
        query.push('}');

        // The gate conjuncts: the ledger at its branch precondition, the
        // anchor absent (create-if-absent forces the conflict), the ticket
        // on its branch precondition, the receipt absent when the effect
        // writes one.
        let ledger_gate = if current == 0 {
            "eq(len(led), 0)"
        } else {
            "eq(len(led), 1)"
        };
        let ticket_gate = match advance {
            ScopeAdvance::Reserve { .. } => "eq(len(tick), 0)",
            _ => "eq(len(tick), 1)",
        };
        let receipt_gate = if receipt_graph_key.is_some() {
            " AND eq(len(rec), 0)"
        } else {
            ""
        };
        // The digest receipt must also be absent (HSP-497): creating it
        // races on its `@upsert` key, so the concurrent loser aborts
        // here and re-reads the winner's receipt.
        let digest_gate = if digest_receipt_graph_key.is_some() {
            " AND eq(len(drec), 0)"
        } else {
            ""
        };
        // The settle-intent guard (HSP-586 review): same pattern as
        // the receipt gates -- evaluated against this transaction's
        // snapshot, so a settler intent declared after the caller's
        // read but before this commit makes the condition false and
        // the whole advance (receipt included) does not land.
        let settle_gate = if settle_guard {
            " AND eq(len(sint), 0)"
        } else {
            ""
        };
        let gate = format!(
            "{ledger_gate} AND eq(len(tok), 0) AND {ticket_gate}{receipt_gate}{digest_gate}{settle_gate}"
        );

        let nquads = match &advance {
            ScopeAdvance::Reserve {
                tenant,
                account,
                declared,
                lease_owner,
                lease_until,
            } => {
                let (in_flight, active) = if current == 0 {
                    (*declared, 1u64)
                } else {
                    (
                        basis.in_flight.saturating_add(*declared),
                        basis.active.saturating_add(1),
                    )
                };
                let mut quads = if current == 0 {
                    format!(
                        "_:led <dgraph.type> \"{led_type}\" .\n\
                         _:led <hodei.quota.key> {key} .\n\
                         _:led <hodei.quota.tenant> {tenant} .\n\
                         _:led <hodei.quota.account> {account} .\n\
                         _:led <hodei.quota.stored> \"{stored}\" .\n\
                         _:led <hodei.quota.in_flight> \"{in_flight}\" .\n\
                         _:led <hodei.quota.active> \"{active}\" .\n\
                         _:led <hodei.quota.revision> \"{revision}\" .\n\
                         _:led <hodei.quota.updated_at> {now} .\n",
                        led_type = LEDGER_TYPE,
                        key = dql_string(ledger_key),
                        tenant = dql_string(tenant),
                        account = dql_string(account),
                        stored = basis.stored,
                        in_flight = in_flight,
                        active = active,
                        revision = next,
                        now = updated_at,
                    )
                } else {
                    format!(
                        "uid(led) <hodei.quota.in_flight> \"{in_flight}\" .\n\
                         uid(led) <hodei.quota.active> \"{active}\" .\n\
                         uid(led) <hodei.quota.revision> \"{revision}\" .\n\
                         uid(led) <hodei.quota.updated_at> {now} .\n",
                        in_flight = in_flight,
                        active = active,
                        revision = next,
                        now = updated_at,
                    )
                };
                quads.push_str(&ticket_nquads(
                    ticket_graph_key,
                    tenant,
                    account,
                    *declared,
                    "reserved",
                    lease_owner,
                    lease_until,
                ));
                quads
            }
            ScopeAdvance::Pin {
                total_so_far,
                more,
                lease_until,
            } => {
                let in_flight = basis.in_flight.saturating_add(*more);
                let mut quads = format!(
                    "uid(led) <hodei.quota.in_flight> \"{in_flight}\" .\n\
                     uid(led) <hodei.quota.revision> \"{revision}\" .\n\
                     uid(led) <hodei.quota.updated_at> {now} .\n",
                    in_flight = in_flight,
                    revision = next,
                    now = updated_at,
                );
                quads.push_str(&format!(
                    "uid(tick) <hodei.quota.ticket.bytes> \"{total}\" .\n\
                     uid(tick) <hodei.quota.ticket.lease_until> {until} .\n",
                    total = total_so_far,
                    until = dql_string(&lease_until.to_rfc3339()),
                ));
                quads
            }
            ScopeAdvance::Consume {
                tenant,
                account,
                stored_new_bytes,
                stored_after,
                ..
            } => {
                let ticket_bytes = read.ticket.as_ref().map(|t| t.bytes).unwrap_or(0);
                let in_flight = basis.in_flight.saturating_sub(ticket_bytes);
                let active = basis.active.saturating_sub(1);
                let mut quads = format!(
                    "uid(led) <hodei.quota.stored> \"{stored}\" .\n\
                     uid(led) <hodei.quota.in_flight> \"{in_flight}\" .\n\
                     uid(led) <hodei.quota.active> \"{active}\" .\n\
                     uid(led) <hodei.quota.revision> \"{revision}\" .\n\
                     uid(led) <hodei.quota.updated_at> {now} .\n",
                    stored = stored_after,
                    in_flight = in_flight,
                    active = active,
                    revision = next,
                    now = updated_at,
                );
                quads.push_str("uid(tick) <hodei.quota.ticket.state> \"settled\" .\n");
                quads.push_str(&receipt_nquads(
                    "rec",
                    receipt_graph_key.expect("the consume carries a receipt"),
                    tenant,
                    account,
                    ticket_graph_key,
                    *stored_new_bytes,
                ));
                // The digest receipt stands in the same transaction as
                // the charge it explains (HSP-497): the charge cannot
                // exist without it, nor it without the charge.
                if let Some(digest_key) = digest_receipt_graph_key {
                    quads.push_str(&receipt_nquads(
                        "drec",
                        digest_key,
                        tenant,
                        account,
                        ticket_graph_key,
                        *stored_new_bytes,
                    ));
                }
                quads
            }
            ScopeAdvance::Declare {
                content_id,
                length,
                transition,
                lease_until,
            } => format!(
                "uid(led) <hodei.quota.revision> \"{revision}\" .\n\
                 uid(led) <hodei.quota.updated_at> {now} .\n\
                 uid(tick) <hodei.quota.ticket.content> {content} .\n\
                 uid(tick) <hodei.quota.ticket.content_bytes> \"{length}\" .\n\
                 uid(tick) <hodei.quota.ticket.content_transition> {transition} .\n\
                 uid(tick) <hodei.quota.ticket.lease_until> {until} .\n",
                revision = next,
                now = updated_at,
                content = dql_string(content_id),
                length = length,
                transition = dql_string(transition.as_str()),
                until = dql_string(&lease_until.to_rfc3339()),
            ),
            ScopeAdvance::Release { ticket_bytes, .. } => {
                let in_flight = basis.in_flight.saturating_sub(*ticket_bytes);
                let active = basis.active.saturating_sub(1);
                format!(
                    "uid(led) <hodei.quota.in_flight> \"{in_flight}\" .\n\
                     uid(led) <hodei.quota.active> \"{active}\" .\n\
                     uid(led) <hodei.quota.revision> \"{revision}\" .\n\
                     uid(led) <hodei.quota.updated_at> {now} .\n\
                     uid(tick) <hodei.quota.ticket.state> \"released\" .\n",
                    in_flight = in_flight,
                    active = active,
                    revision = next,
                    now = updated_at,
                )
            }
        };
        // The anchor of the next revision, created only when absent: two
        // writers advancing from the same revision race on the SAME key,
        // and the `@upsert` index aborts the loser. The previous anchor
        // goes away with the advance, and only behind the same gate: what
        // the gate refused is never deleted.
        let anchor = format!(
            "_:tok <dgraph.type> \"{token_type}\" .\n\
             _:tok <hodei.quota.token.key> {next_token} .\n",
            token_type = TOKEN_TYPE,
            next_token = dql_string(&next_token),
        );
        let blocks = vec![GraphMutationBlock {
            cond: Some(gate),
            set_nquads: format!("{nquads}{anchor}"),
            delete_nquads: if current > 0 {
                "uid(prev) * * .\n".to_owned()
            } else {
                String::new()
            },
        }];
        match self
            .client
            .upsert(GraphUpsertTransaction {
                query,
                blocks,
                commit_now: true,
            })
            .await
        {
            Ok(response) => {
                require_no_errors(&response.json)?;
                // These are the same variables used by the conditional gate;
                // an acknowledged commit alone does not establish its effect.
                let count = |key: &str| {
                    response
                        .json
                        .get(key)
                        .and_then(Value::as_array)
                        .map(Vec::len)
                };
                let expected_ledger = usize::from(current > 0);
                let expected_ticket = usize::from(!matches!(advance, ScopeAdvance::Reserve { .. }));
                let ledger = count("check_led").ok_or_else(|| {
                    QuotaGraphError::Corrupt("missing transaction ledger witness".into())
                })?;
                let ticket = count("check_tick").ok_or_else(|| {
                    QuotaGraphError::Corrupt("missing transaction ticket witness".into())
                })?;
                let token = count("check_tok").ok_or_else(|| {
                    QuotaGraphError::Corrupt("missing transaction token witness".into())
                })?;
                let receipt = if receipt_graph_key.is_some() {
                    count("check_rec").ok_or_else(|| {
                        QuotaGraphError::Corrupt("missing transaction receipt witness".into())
                    })?
                } else {
                    0
                };
                let digest_receipt = if digest_receipt_graph_key.is_some() {
                    count("check_drec").ok_or_else(|| {
                        QuotaGraphError::Corrupt(
                            "missing transaction digest receipt witness".into(),
                        )
                    })?
                } else {
                    0
                };
                let settle_intent = if settle_guard {
                    count("check_sint").ok_or_else(|| {
                        QuotaGraphError::Corrupt(
                            "missing transaction settle-intent witness".into(),
                        )
                    })?
                } else {
                    0
                };
                Ok(ledger == expected_ledger
                    && ticket == expected_ticket
                    && token == 0
                    && receipt == 0
                    && digest_receipt == 0
                    && settle_intent == 0)
            }
            Err(GraphClientError::UpsertConflict { .. }) => Ok(false),
            Err(error) => Err(QuotaGraphError::unavailable(error)),
        }
    }
}

/// What one advance of the scope does, said as data so the transaction
/// builder stays one function with one gate shape.
#[derive(Debug, Clone, Copy)]
enum ScopeAdvance<'a> {
    /// A new reservation: create the ticket, take its bytes in flight.
    Reserve {
        tenant: &'a str,
        account: &'a str,
        declared: u64,
        lease_owner: &'a str,
        lease_until: DateTime<Utc>,
    },
    /// A chunk pin: the ticket's bytes grow to the running total.
    Pin {
        total_so_far: u64,
        more: u64,
        lease_until: DateTime<Utc>,
    },
    /// A consumption: stored grows, the ticket settles, the receipt stands.
    /// With `expired_at` set (HSP-507 intent completion), the ticket
    /// gate additionally requires the lease dead at that cutoff and
    /// the ticket still carrying `content_id` as its declared intent,
    /// so a renewal between read and commit is never settled from
    /// under its live writer.
    ///
    /// With `guard_no_other_settle_intent` set (HSP-586 review: an
    /// adopter's completion creating the digest receipt at zero),
    /// the gate additionally requires that **no** other reserved
    /// ticket in the tenant carries a settler's intent for the same
    /// content **at the commit snapshot** -- the check a caller made
    /// before the transaction is only a candidate set, and a settler
    /// declaring in the interleave must abort this receipt so the
    /// completion retries and defers without one, leaving the
    /// charge to the settler who owns it.
    Consume {
        tenant: &'a str,
        account: &'a str,
        stored_new_bytes: u64,
        stored_after: u64,
        expired_at: Option<DateTime<Utc>>,
        content_id: Option<&'a str>,
        guard_no_other_settle_intent: bool,
    },
    /// A durable intent declaration (HSP-507): the ticket's content
    /// predicates are written and its lease renewed; the ledger
    /// counters do not move. The transition kind (HSP-586) is
    /// persisted beside them.
    Declare {
        content_id: &'a str,
        length: u64,
        transition: ContentTransition,
        lease_until: DateTime<Utc>,
    },
    /// An abort: the ticket's reservation comes back.
    Release {
        ticket_bytes: u64,
        expired_at: Option<DateTime<Utc>>,
    },
}

/// The N-Quads that write one ticket row.
fn ticket_nquads(
    key: &str,
    tenant: &str,
    account: &str,
    bytes: u64,
    state: &str,
    owner: &str,
    lease_until: &DateTime<Utc>,
) -> String {
    format!(
        "_:tick <dgraph.type> \"{ticket_type}\" .\n\
         _:tick <hodei.quota.ticket.key> {key} .\n\
         _:tick <hodei.quota.ticket.tenant> {tenant} .\n\
         _:tick <hodei.quota.ticket.account> {account} .\n\
         _:tick <hodei.quota.ticket.bytes> \"{bytes}\" .\n\
         _:tick <hodei.quota.ticket.state> \"{state}\" .\n\
         _:tick <hodei.quota.ticket.owner> {owner} .\n\
         _:tick <hodei.quota.ticket.lease_until> {until} .\n",
        ticket_type = TICKET_TYPE,
        key = dql_string(key),
        tenant = dql_string(tenant),
        account = dql_string(account),
        bytes = bytes,
        state = state,
        owner = dql_string(owner),
        until = dql_string(&lease_until.to_rfc3339()),
    )
}

/// The N-Quads that write one receipt row. `label` is the blank-node
/// label: a consumption that writes two receipts (per-ticket and
/// per-digest) must label them apart, or Dgraph fuses both rows into
/// one node and the first key is lost (HSP-497).
fn receipt_nquads(
    label: &str,
    key: &str,
    tenant: &str,
    account: &str,
    ticket_key: &str,
    bytes: u64,
) -> String {
    format!(
        "_:{label} <dgraph.type> \"{receipt_type}\" .\n\
         _:{label} <hodei.quota.receipt.key> {key} .\n\
         _:{label} <hodei.quota.receipt.tenant> {tenant} .\n\
         _:{label} <hodei.quota.receipt.account> {account} .\n\
         _:{label} <hodei.quota.receipt.ticket> {ticket} .\n\
         _:{label} <hodei.quota.receipt.bytes> \"{bytes}\" .\n\
         _:{label} <hodei.quota.receipt.at> {at} .\n",
        receipt_type = RECEIPT_TYPE,
        key = dql_string(key),
        tenant = dql_string(tenant),
        account = dql_string(account),
        ticket = dql_string(ticket_key),
        bytes = bytes,
        at = dql_string(&Utc::now().to_rfc3339()),
    )
}

/// The counter an int predicate names, when the node carries it.
fn counter_of(node: &Value, predicate: &str) -> Option<u64> {
    node.get(predicate).and_then(Value::as_u64)
}

/// The text a string predicate names, when the node carries it.
fn text_of(node: &Value, predicate: &str) -> Option<String> {
    node.get(predicate)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Runs one DQL query and answers its data, refusing the error arrays the
/// wire may carry.
async fn query_json(client: &GraphClient, query: &str) -> Result<Value, QuotaGraphError> {
    let response = client
        .execute_dql(query)
        .await
        .map_err(QuotaGraphError::unavailable)?;
    require_no_errors(&response.json)?;
    Ok(response.json)
}

/// A server-side refusal travels inside the JSON: it is never read as a
/// successful answer.
fn require_no_errors(json: &Value) -> Result<(), QuotaGraphError> {
    let empty: Vec<Value> = Vec::new();
    let errors = json
        .get("errors")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    if errors.is_empty() {
        return Ok(());
    }
    let text = errors
        .iter()
        .filter_map(|error| error.get("message").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("; ");
    Err(QuotaGraphError::Unavailable(if text.is_empty() {
        format!("{errors:?}")
    } else {
        text
    }))
}

/// Applies the additive DDL slice of this adapter. Idempotent, bounded:
/// two stores opening at once alter the same additive slice, and Dgraph
/// refuses one of them while the indexes settle.
async fn apply_quota_schema(client: &GraphClient) -> Result<(), QuotaGraphError> {
    let mut last = String::new();
    for attempt in 1..=MAX_ATTEMPTS {
        match client.alter_schema(QUOTA_SCHEMA_DQL).await {
            Ok(()) => return Ok(()),
            Err(error) if attempt < MAX_ATTEMPTS => {
                last = error.to_string();
                tokio::time::sleep(RETRY_BASE * attempt as u32).await;
            }
            Err(error) => return Err(QuotaGraphError::unavailable(error)),
        }
    }
    Err(QuotaGraphError::Unavailable(format!(
        "the quota DDL slice did not settle after {MAX_ATTEMPTS} attempts: {last}"
    )))
}

/// The durable authority of the accounts' stored bytes, over the graph.
///
/// This is the production implementation of
/// [`crate::quota::StoredBytesAuthority`]: every account's ledger is ONE
/// scope arbitrated by the guard, so two replicas that admit at the
/// same time are decided by the server and not by two locks. The
/// counters live in the graph, so they survive a restart of the process
/// and every replica of the deployment reads the same ones.
#[derive(Clone)]
pub struct DgraphQuotaAuthority {
    /// The persistent ledger.
    store: Arc<DgraphQuotaStore>,
    /// The tenant the accounts are keyed under.
    tenant: Tenant,
    /// The limits the deployment declared: the authority decides them.
    limits: QuotaLimits,
    /// How long a reservation holds its room before the reconciler takes
    /// it back: the worker that stops talking (a crash, a pod that dies)
    /// must not hold the account's room forever.
    lease_secs: i64,
    /// Per-instance time source; no shared global clock is changed by a test.
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for DgraphQuotaAuthority {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DgraphQuotaAuthority")
            .field("store", &self.store)
            .field("tenant", &self.tenant)
            .field("limits", &self.limits)
            .field("lease_secs", &self.lease_secs)
            .finish_non_exhaustive()
    }
}

impl DgraphQuotaAuthority {
    /// How long a reservation holds its room before the reconciler takes
    /// it back.
    const DEFAULT_LEASE_SECS: i64 = 300;

    /// Opens the authority over a store that is already open.
    pub fn new(store: Arc<DgraphQuotaStore>, tenant: Tenant, limits: QuotaLimits) -> Self {
        Self {
            store,
            tenant,
            limits,
            lease_secs: Self::DEFAULT_LEASE_SECS,
            clock: Arc::new(SystemClock),
        }
    }

    /// Uses an instance-local time source for admission, renewal and expiry.
    ///
    /// Production uses the system clock. Controlled clocks let replicas share
    /// a deterministic timeline without changing another deployment's clock.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// The lease a reservation holds until it dies.
    fn lease_until(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        now + chrono::Duration::seconds(self.lease_secs)
    }

    /// The authority with a lease of its own.
    ///
    /// The lease is how long a reservation holds its room before the
    /// reconciler takes it back. It is the backstop of a worker that
    /// died without releasing: the room comes back when the lease dies,
    /// and not before.
    pub fn with_lease_secs(mut self, lease_secs: i64) -> Self {
        self.lease_secs = lease_secs;
        self
    }

    /// The reconciler: releases what the workers that died left behind.
    ///
    /// The room of a dead worker comes back here, and not before: until
    /// the lease dies the reservation is still somebody's, because a
    /// worker that is slow is not a worker that is dead.
    pub async fn reconcile(&self) -> Result<usize, QuotaAuthorityFailure> {
        let released = self
            .store
            .release_expired(self.clock.now())
            .await
            .map_err(unavailable_failure)?;
        Ok(released.len())
    }
}

/// The graph's failure in the language of the authority.
fn unavailable_failure(error: QuotaGraphError) -> QuotaAuthorityFailure {
    QuotaAuthorityFailure::Unavailable(error.to_string())
}

/// The failure of one operation in the language of the authority.
fn authority_failure(failure: QuotaFailure) -> QuotaAuthorityFailure {
    match failure {
        QuotaFailure::Refusal(refusal) => QuotaAuthorityFailure::Refused(refusal),
        QuotaFailure::Graph(error) => unavailable_failure(error),
    }
}

#[async_trait]
impl StoredBytesAuthority for DgraphQuotaAuthority {
    async fn reserve(
        &self,
        account: &str,
        ticket: &str,
        declared: Option<u64>,
    ) -> Result<u64, QuotaAuthorityFailure> {
        // The basis of the decision is the state the authority holds: the
        // store arbitrates the write against THAT revision, so a replica
        // that read the same state as another one is decided by the
        // server and not by the order the two arrived in.
        let observed = self
            .store
            .observe(&self.tenant, account)
            .await
            .map_err(unavailable_failure)?;
        let reserved = self
            .store
            .reserve(
                &self.tenant,
                account,
                ticket,
                &observed,
                declared,
                &self.limits,
                ticket,
                self.lease_until(self.clock.now()),
            )
            .await
            .map_err(authority_failure)?;
        Ok(reserved.reserved)
    }

    async fn pin(
        &self,
        account: &str,
        ticket: &str,
        total_so_far: u64,
    ) -> Result<(), QuotaAuthorityFailure> {
        self.store
            .pin_timed(
                &self.tenant,
                account,
                ticket,
                total_so_far,
                &self.limits,
                false,
                || {
                    let now = self.clock.now();
                    Ok((now, self.lease_until(now)))
                },
            )
            .await
            .map_err(authority_failure)?;
        Ok(())
    }

    async fn renew_for(
        &self,
        account: &str,
        ticket: &str,
        total_so_far: u64,
        ttl: Duration,
    ) -> Result<(), QuotaAuthorityFailure> {
        let duration = chrono::Duration::from_std(ttl)
            .map_err(|error| QuotaAuthorityFailure::Unavailable(error.to_string()))?;
        self.store
            .pin_timed(
                &self.tenant,
                account,
                ticket,
                total_so_far,
                &self.limits,
                true,
                || {
                    let now = self.clock.now();
                    now.checked_add_signed(duration)
                        .map(|until| (now, until))
                        .ok_or_else(|| {
                            QuotaGraphError::Unavailable(
                                "the session TTL exceeds the supported clock range".into(),
                            )
                        })
                },
            )
            .await
            .map_err(authority_failure)
    }

    async fn consume(
        &self,
        account: &str,
        ticket: &str,
        stored_new_bytes: u64,
    ) -> Result<(), QuotaAuthorityFailure> {
        // The receipt answers to the ticket: the re-delivery of the same
        // consumption finds it and replays the committed answer, so the
        // bytes are counted once however many times the commit is driven.
        self.store
            .consume(
                &self.tenant,
                account,
                ticket,
                stored_new_bytes,
                ticket,
                self.clock.now(),
            )
            .await
            .map_err(unavailable_failure)?;
        Ok(())
    }

    async fn consume_content(
        &self,
        account: &str,
        ticket: &str,
        content_id: &str,
        stored_new_bytes: u64,
    ) -> Result<(), QuotaAuthorityFailure> {
        // The receipt answers to the ticket AND to the digest (HSP-497):
        // the first settlement of the digest charges, every later one
        // replays at zero, and a lost ACK finds the ticket receipt.
        self.store
            .consume_content(
                &self.tenant,
                account,
                ticket,
                stored_new_bytes,
                ticket,
                content_id,
                self.clock.now(),
            )
            .await
            .map_err(unavailable_failure)?;
        Ok(())
    }

    async fn declare_content(
        &self,
        account: &str,
        ticket: &str,
        content_id: &str,
        length: u64,
        transition: ContentTransition,
    ) -> Result<(), QuotaAuthorityFailure> {
        let now = self.clock.now();
        self.store
            .declare_content(
                &self.tenant,
                account,
                ticket,
                content_id,
                length,
                transition,
                self.lease_until(now),
                now,
            )
            .await
            .map_err(unavailable_failure)
    }

    async fn adopt_content(
        &self,
        account: &str,
        ticket: &str,
        content_id: &str,
        stored_new_bytes: u64,
    ) -> Result<(), QuotaAuthorityFailure> {
        // Adoption (HSP-507): the receipt answers to the ticket AND to
        // the digest, exactly as a settlement -- the charge is always
        // waived, and while another intent stands no digest receipt is
        // created either: the standing intent owns the charge.
        self.store
            .adopt_content(
                &self.tenant,
                account,
                ticket,
                stored_new_bytes,
                ticket,
                content_id,
                self.clock.now(),
            )
            .await
            .map_err(unavailable_failure)?;
        Ok(())
    }

    async fn pending_content_intents(
        &self,
    ) -> Result<Vec<PendingContent>, QuotaAuthorityFailure> {
        self.store
            .pending_content_intents(&self.tenant, self.clock.now())
            .await
            .map_err(unavailable_failure)
    }

    async fn complete_content_intent(
        &self,
        intent: &PendingContent,
    ) -> Result<bool, QuotaAuthorityFailure> {
        self.store
            .complete_content_intent(
                &self.tenant,
                &intent.account,
                &intent.ticket,
                &intent.content_id,
                intent.length,
                &intent.ticket,
                self.clock.now(),
            )
            .await
            .map_err(unavailable_failure)
    }

    async fn release_content_intent(
        &self,
        intent: &PendingContent,
    ) -> Result<(), QuotaAuthorityFailure> {
        // The cutoff is revalidated inside the release transaction,
        // so a renewal that landed after the reconciler's snapshot
        // leaves the ticket alive instead of releasing it plain.
        self.store
            .release_content_intent(
                &self.tenant,
                &intent.account,
                &intent.ticket,
                self.clock.now(),
            )
            .await
            .map_err(unavailable_failure)?;
        Ok(())
    }

    async fn release(&self, account: &str, ticket: &str) -> Result<(), QuotaAuthorityFailure> {
        self.store
            .release(&self.tenant, account, ticket)
            .await
            .map_err(unavailable_failure)?;
        Ok(())
    }

    fn the_name(&self) -> &'static str {
        "dgraph"
    }

    async fn observe(&self, account: &str) -> Result<QuotaUsage, QuotaAuthorityFailure> {
        let observed = self
            .store
            .observe(&self.tenant, account)
            .await
            .map_err(unavailable_failure)?;
        Ok(QuotaUsage {
            stored_bytes: observed.stored,
            in_flight_bytes: observed.in_flight,
            active_uploads: observed.active as usize,
            limits: self.limits.clone(),
        })
    }
}
