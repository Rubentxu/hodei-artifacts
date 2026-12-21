//! The ports of the evidence context.
//!
//! The contracts are the ones of the plan, and they are contracts of the
//! domain, not of a store: nothing here mentions a record identifier of a
//! database, a transaction, or a table. An adapter is free to be a database,
//! a file, or an in-memory map, and the domain does not find out.
//!
//! The delivery semantics are **at least once, with idempotent consumers**.
//! Saying "exactly once" would be a claim that has to be proven end to end,
//! including the side effects, and nothing here proves it. What the
//! contract does guarantee is that a repeated delivery is recognizable: the
//! idempotency key is part of the event, so a consumer can tell a repeat
//! from a new fact.

use crate::domain::content::ContentDigest;
use crate::domain::event::{EventEnvelope, EventId, EventType};
use crate::domain::evidence::{EvidenceId, EvidenceRecord};
use crate::domain::idempotency::IdempotencyKey;
use crate::domain::ingestion::IngestionEnvelope;

pub mod graph;
use async_trait::async_trait;
use std::fmt;

/// The store of accepted evidence.
#[async_trait]
pub trait EvidenceStore: Send + Sync {
    /// Stores an accepted piece of evidence and returns its identity.
    ///
    /// Storing the same record twice returns the same identity: the store
    /// is idempotent for the same record.
    async fn put(&self, evidence: EvidenceRecord) -> Result<EvidenceId, StoreError>;

    /// Reads a piece of evidence by its identity.
    ///
    /// It returns nothing when there is no such record. Absence is not an
    /// error: the caller asked whether it is there.
    async fn get(&self, id: &EvidenceId) -> Result<Option<EvidenceRecord>, StoreError>;

    /// Reads the last piece of evidence a producer delivered under an
    /// external identity.
    ///
    /// The external identity is what tells Hodei that two deliveries are
    /// about the same thing: the same run, the same report, the same
    /// artefact. It is how the ingestion tells a repetition from a revision.
    async fn find_by_external_id(
        &self,
        producer: &crate::domain::evidence::Producer,
        external_id: &str,
    ) -> Result<Option<EvidenceRecord>, StoreError>;

    /// Reads the pieces of evidence that speak about a subject.
    ///
    /// The trust capsule is assembled from them, so the question "what do
    /// we know about this artefact" has to be answerable from the store
    /// and not by a scan of everything.
    ///
    /// The evidence of **other accounts** is never returned: the account
    /// is part of the question and not a filter that a caller can forget.
    async fn evidence_of_subject(
        &self,
        account: &str,
        subject: &kernel::Hrn,
    ) -> Result<Vec<EvidenceRecord>, StoreError>;
}

/// The position the ledger expects a stream to be at.
///
/// This is the optimistic concurrency of the ledger: the writer says where it
/// believes the stream is, and the ledger refuses when the stream moved. It
/// is what lets two writers work without a global lock.
///
/// The position that was expected is the **last written** one, so the event
/// that follows goes to the next position. A stream that has no events yet
/// is `Absent`, and the first event goes to position zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpectedVersion {
    /// The last written position is this one.
    At(u64),
    /// The stream has no events yet.
    Absent,
}

impl ExpectedVersion {
    /// Whether the given position is the one that was expected.
    pub fn accepts(&self, current: Option<u64>) -> bool {
        match self {
            Self::At(position) => current == Some(*position),
            Self::Absent => current.is_none(),
        }
    }

    /// The position the next event occupies when the expectation holds.
    pub fn next_position(&self) -> u64 {
        match self {
            Self::At(position) => position + 1,
            Self::Absent => 0,
        }
    }
}

/// The error of an append that did not happen.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LedgerError {
    /// The stream moved while the writer was working.
    #[error("the stream is at version {actual:?} and the writer expected {expected:?}")]
    VersionConflict {
        /// What the writer expected.
        expected: String,
        /// Where the stream really is.
        actual: Option<u64>,
    },
    /// The event was already written.
    #[error("the event was already recorded")]
    Duplicate,
    /// The event cannot be written as it is.
    #[error("the event cannot be recorded: {0}")]
    InvalidEvent(String),
    /// The store is not available.
    #[error("the ledger is not available: {0}")]
    Unavailable(String),
}

/// The cursor of a read over the ledger.
///
/// The cursor is a position in the history, not an offset into a table. A
/// consumer that stops and resumes with the same cursor continues where it
/// left, and it does not miss or repeat an event because the ledger grew.
///
/// The position is the one of the **next event to read**, so the cursor at
/// the beginning of a stream is position zero and the first event of the
/// stream is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerCursor {
    /// The stream the cursor is in.
    pub stream_id: String,
    /// The position of the next event to read.
    pub next_position: u64,
}

impl LedgerCursor {
    /// A cursor at the beginning of a stream.
    pub fn start_of(stream_id: impl Into<String>) -> Self {
        Self {
            stream_id: stream_id.into(),
            next_position: 0,
        }
    }

    /// A cursor that continues at a position.
    pub fn from_position(stream_id: impl Into<String>, position: u64) -> Self {
        Self {
            stream_id: stream_id.into(),
            next_position: position,
        }
    }
}

/// A page of events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventPage {
    /// The events, in order.
    pub events: Vec<EventEnvelope>,
    /// The cursor to resume from, when there are more.
    pub next_cursor: Option<LedgerCursor>,
}

impl EventPage {
    /// Whether the page is the last one.
    pub fn is_last(&self) -> bool {
        self.next_cursor.is_none()
    }
}

/// The store of the raw content of the evidence.
///
/// The content is kept by its digest, and it is kept because the evidence
/// has to be verifiable later: a claim without the bytes it claims cannot be
/// checked again.
#[async_trait]
pub trait ContentStore: Send + Sync {
    /// Keeps the content and returns its digest.
    ///
    /// Keeping the same content twice is not an error: the content is
    /// identified by its digest, so it is stored once.
    async fn put(&self, content: Vec<u8>) -> Result<ContentDigest, StoreError>;

    /// Reads the content of a digest.
    ///
    /// It returns nothing when there is no such content.
    async fn get(&self, digest: &ContentDigest) -> Result<Option<Vec<u8>>, StoreError>;

    /// The size of a content, in bytes, WITHOUT reading it.
    ///
    /// It is what a budget asks before loading: a whole
    /// blob is not downloaded just to truncate it afterwards. None if the content is not there:
    /// absence is not an error, it is an answer.
    async fn size(&self, digest: &ContentDigest) -> Result<Option<u64>, StoreError>;
}

/// The authenticator of the producer of an envelope.
///
/// It answers one question: does this envelope really come from the producer
/// it says, and is the producer allowed to speak for that account. The
/// question is asked BEFORE anything is accepted, because an envelope that
/// nobody vouched for must not reach the store.
#[async_trait]
pub trait EnvelopeAuthenticator: Send + Sync {
    /// Authenticates an envelope.
    async fn authenticate(&self, envelope: &IngestionEnvelope) -> Result<(), AuthenticationError>;
}

/// The error of an envelope that could not be authenticated.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthenticationError {
    /// The signature does not match what the envelope says.
    #[error("the signature does not match the envelope")]
    InvalidSignature,
    /// The producer is not known.
    #[error("the producer is not known")]
    UnknownProducer,
    /// The producer may not speak for that account.
    #[error("the producer may not speak for that account")]
    NotAllowedForAccount,
    /// The authenticator is not available.
    #[error("the authenticator is not available")]
    Unavailable,
}

/// The ledger of events.
///
/// The ledger is the durable history: what Hodei accepted and changed, in
/// order. The graph is a projection of it, and the projection can be thrown
/// away and rebuilt. This cannot.
#[async_trait]
pub trait EventLedger: Send + Sync {
    /// Appends an event to a stream.
    ///
    /// The writer says which position it believes it is writing at, and the
    /// ledger refuses when the stream moved. The refusal is not a failure to
    /// retry blindly: the writer has to look again.
    async fn append(
        &self,
        expected: ExpectedVersion,
        event: EventEnvelope,
    ) -> Result<EventId, LedgerError>;

    /// Reads a page of events after a cursor.
    async fn read(&self, cursor: LedgerCursor, limit: usize) -> Result<EventPage, LedgerError>;

    /// Where a stream is.
    ///
    /// It is the position of the last event of the stream, or nothing when
    /// the stream has no events yet. A writer asks for it before it writes,
    /// and writes at the position that follows.
    async fn position(&self, stream_id: &str) -> Result<Option<u64>, LedgerError>;

    /// Finds the event a delivery already recorded, by its stable key.
    ///
    /// The key is the identity of the delivery, so the same delivery
    /// retried after an interruption -- including one whose response was
    /// lost after the write -- finds the event it already wrote, at
    /// whatever position the stream has reached since, instead of
    /// appending a second copy. The recorded event itself is returned,
    /// not just its identity: the key does not carry the payload, so
    /// the caller verifies that the event it is about to take as this
    /// delivery's confirmation actually says what this delivery meant
    /// to record. Absence is `Ok(None)`: the caller may append. An
    /// unavailable store is an error, never an absence: a caller that
    /// cannot tell whether the event is there must not write blindly
    /// nor report success.
    ///
    /// The default implementation scans the stream by pages, which
    /// keeps every adapter correct without new obligations; an adapter
    /// with a keyed lookup overrides it.
    async fn find_by_idempotency_key(
        &self,
        stream_id: &str,
        key: &IdempotencyKey,
        event_type: &EventType,
    ) -> Result<Option<EventEnvelope>, LedgerError> {
        let mut cursor = LedgerCursor::start_of(stream_id);
        loop {
            let page = self.read(cursor.clone(), FIND_SCAN_PAGE).await?;
            for event in &page.events {
                if event.event_type() == event_type && event.idempotency_key() == Some(key) {
                    return Ok(Some(event.clone()));
                }
            }
            match page.next_cursor {
                Some(next) => {
                    if next.next_position <= cursor.next_position {
                        return Err(LedgerError::InvalidEvent(format!(
                            "the stream '{stream_id}' did not advance while being scanned"
                        )));
                    }
                    cursor = next;
                }
                None => return Ok(None),
            }
        }
    }
}

/// The page size of the default stable-key scan.
const FIND_SCAN_PAGE: usize = 1_000;

/// The error of a store that cannot do its job.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    /// The store is not available.
    #[error("the evidence store is not available: {0}")]
    Unavailable(String),
    /// The record cannot be stored as it is.
    #[error("the evidence cannot be stored: {0}")]
    InvalidRecord(String),
}

/// The delivery guarantee of the ledger.
///
/// The plan is explicit: at least once, with idempotent consumers, unless a
/// store can give something stronger without coupling the domain to it. The
/// domain does not know which one it has, so it states the weaker one and
/// makes the consumer idempotent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryGuarantee {
    /// The event can arrive more than once, and the consumer has to
    /// recognize the repeat.
    AtLeastOnceWithIdempotentConsumers,
}

impl fmt::Display for DeliveryGuarantee {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("at least once, with idempotent consumers")
    }
}
