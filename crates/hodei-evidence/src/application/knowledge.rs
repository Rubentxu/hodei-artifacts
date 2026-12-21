//! The bounded knowledge query: the five separated dimensions of what a
//! read of the evidence graph knows, the authorization of every edge it
//! returns, and the coherent continuation of a paged answer.
//!
//! A query that walks the graph and comes back with edges and a verdict
//! is not yet an answer. What the caller needs is the state of every
//! claim the answer makes, and the five dimensions name them apart:
//!
//! * **coverage** — what the walk covered. A walk that exhausted the
//!   whole reachable frontier measured the question; a walk that stopped
//!   at a limit covered it only in part; a question nobody walked is
//!   unknown. The absence of an edge in a PARTIAL read proves nothing:
//!   partial is not absence, and the dimension says so.
//! * **authenticity** — of every edge the answer returns: does the
//!   evidence that supports it hold? An edge whose support was read and
//!   verifies is accredited; an edge whose support is missing or does
//!   not verify is a claim the answer still returns, declared as such.
//! * **contradiction** — among the verified supports the answer read:
//!   did two of them, under the same producer identity, say two
//!   different things? A contradiction nobody could check for is not an
//!   absence of contradiction.
//! * **freshness** — of the supports the answer read: the window they
//!   were observed in and the ones whose validity has ended. A fresh
//!   source does not turn a partial read into a whole one.
//! * **read_set** — the manifest of what the query itself read, so the
//!   answer can be checked and re-checked later against the world.
//!
//! The contract that makes the separation honest is the one the
//! contextual risk report holds: a dimension nobody measured says
//! **unknown**, and unknown is not zero; a dimension measured only in
//! part says **partial**, and names what it did not cover; every
//! dimension says WHERE its answer came from.
//!
//! The edge authorization and the pagination are pure rules over the
//! relations the walk returned: every edge the answer carries passed its
//! own authorization, the edges that did not pass are counted and never
//! returned, and the cursor continues the SAME ordered result — a page
//! that would skip or repeat an element answers that the world moved
//! instead of guessing.

use crate::domain::content::ContentDigest;
use crate::domain::evidence::{EvidenceRecord, EvidenceVerification, VerificationStatus};
use crate::domain::graph::GraphRelation;
use crate::domain::read_set::{ReadSet, ReadStamp};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// The version of the knowledge report contract.
pub const KNOWLEDGE_REPORT_VERSION: &str = "1.0.0";

/// The state of one dimension's measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DimensionState {
    /// Measured, and the measurement covered the whole question.
    Measured,
    /// Measured only in part; the rest was not covered, and the
    /// coverage says what was left out. The absence of an edge in a
    /// partial read is not the absence of the fact.
    Partial,
    /// Not measured. Not a zero, not a refusal: an absence of
    /// knowledge, said as such.
    Unknown,
}

impl DimensionState {
    /// The name of the state.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Measured => "measured",
            Self::Partial => "partial",
            Self::Unknown => "unknown",
        }
    }

    /// Whether the state is an absence of knowledge.
    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }
}

/// How much of a dimension the answer covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeCoverage {
    /// The measurement covered everything the question is about.
    Complete,
    /// The measurement covered some of it; every thing it did not
    /// cover is named.
    Partial {
        /// What was left out.
        missing: Vec<String>,
    },
    /// Nothing was measured.
    Unmeasured,
}

/// Where one dimension's answer came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct KnowledgeSource {
    /// The name of the source: `knowledge-graph`, `evidence-store`.
    pub name: String,
    /// How the answer was derived: `bounded-traversal`,
    /// `support-read`.
    pub method: String,
    /// What the source answered about, in the words the walk's
    /// receipt uses: the limits and the reasons it declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The moment the source was observed.
    pub observed_at: DateTime<Utc>,
}

impl KnowledgeSource {
    /// A source of the graph walk.
    pub fn graph(trace_detail: Option<String>, observed_at: DateTime<Utc>) -> Self {
        Self {
            name: "knowledge-graph".to_string(),
            method: "bounded-traversal".to_string(),
            detail: trace_detail,
            observed_at,
        }
    }

    /// A source of the support reads.
    pub fn evidence_store(detail: Option<String>, observed_at: DateTime<Utc>) -> Self {
        Self {
            name: "evidence-store".to_string(),
            method: "support-read".to_string(),
            detail,
            observed_at,
        }
    }
}

/// One accredited edge of the answer, with the support the answer read
/// for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct KnowledgeEdge {
    /// The type of the relation.
    pub relation: String,
    /// The node the relation starts at.
    pub from: String,
    /// The node the relation ends at.
    pub to: String,
    /// The evidence that supports the relation. A support recorded
    /// under a record identity travels as that identity and resolves
    /// to that record. A historical support recorded under the content
    /// digest travels as the digest: it resolves only when exactly one
    /// record of the subject holds that content, and stays
    /// indeterminate -- unattributed, accredited by no record -- when
    /// several do. The authenticity dimension and its coverage say so.
    pub evidence_id: String,
    /// When the relation was observed.
    pub observed_at: DateTime<Utc>,
}

impl KnowledgeEdge {
    /// The view of a graph relation.
    pub fn of(relation: &GraphRelation) -> Self {
        Self {
            relation: relation.relation.as_str().to_string(),
            from: relation.from.to_string(),
            to: relation.to.to_string(),
            evidence_id: relation.evidence_id.to_string(),
            observed_at: relation.observed_at,
        }
    }

    /// The key of the edge in the total order of an answer: the
    /// relation, its two ends and its support, in one stable text.
    pub fn key(&self) -> String {
        format!("{}|{}|{}|{}", self.relation, self.from, self.to, self.evidence_id)
    }
}

/// The keys of an answer, in the total order, with the fingerprint that
/// pins the set they belong to.
///
/// The continuation of a paged answer is coherent because the order is
/// total and pinned: a second page is read against the fingerprint of
/// the first, and a set that moved between the pages says so instead of
/// silently skipping or repeating an element.
pub fn order_of(edges: &[KnowledgeEdge]) -> (Vec<String>, String) {
    let mut keys: Vec<String> = edges.iter().map(|edge| edge.key()).collect();
    keys.sort();
    keys.dedup();
    let fingerprint = ContentDigest::of_bytes(keys.join("\n").as_bytes()).to_string();
    (keys, fingerprint)
}

/// Why a cursor could not continue an answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CursorError {
    /// The cursor is not a cursor this contract wrote.
    #[error("the continuation is not well formed")]
    Malformed,
    /// The result the cursor pins is not the result of this answer:
    /// the world (or the authorization) moved between the pages, and
    /// continuing would skip or repeat an element.
    #[error("the paged result moved since the page the cursor continues")]
    Moved,
}

/// The opaque continuation of a paged answer.
///
/// The text is `v1 <fingerprint> <last key>` with the parts separated by
/// spaces and the last key carried in its hexadecimal form, so the whole
/// cursor is one token without whitespace.
pub fn encode_cursor(fingerprint: &str, last_key: &str) -> String {
    let mut hexed = String::with_capacity(last_key.len() * 2);
    for byte in last_key.as_bytes() {
        hexed.push_str(&format!("{byte:02x}"));
    }
    format!("v1 {fingerprint} {hexed}")
}

/// The cursor a client brought back, decoded.
pub fn decode_cursor(text: &str) -> Result<(String, String), CursorError> {
    let mut parts = text.split(' ');
    let version = parts.next().ok_or(CursorError::Malformed)?;
    if version != "v1" {
        return Err(CursorError::Malformed);
    }
    let fingerprint = parts.next().ok_or(CursorError::Malformed)?;
    let hexed = parts.next().ok_or(CursorError::Malformed)?;
    if parts.next().is_some() {
        return Err(CursorError::Malformed);
    }
    if hexed.len() % 2 != 0 || !hexed.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(CursorError::Malformed);
    }
    let mut bytes = Vec::with_capacity(hexed.len() / 2);
    let hex_pairs: Vec<(char, char)> = hexed
        .chars()
        .collect::<Vec<char>>()
        .chunks(2)
        .map(|pair| (pair[0], pair[1]))
        .collect();
    for (high, low) in hex_pairs {
        let high = high.to_digit(16).ok_or(CursorError::Malformed)? as u8;
        let low = low.to_digit(16).ok_or(CursorError::Malformed)? as u8;
        bytes.push((high << 4) | low);
    }
    let last_key = String::from_utf8(bytes).map_err(|_| CursorError::Malformed)?;
    Ok((fingerprint.to_string(), last_key))
}

/// One page of an answer, and the cursor that continues it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryPage {
    /// The edges of the page, in the order of the answer.
    pub edges: Vec<KnowledgeEdge>,
    /// The cursor that continues the answer, when edges are left.
    pub next_cursor: Option<String>,
}

/// The page of an ordered result the cursor asks for.
///
/// The `keys` and the `fingerprint` are recomputed from THIS answer's
/// authorized edges: a cursor whose fingerprint is not the fingerprint
/// of this answer refuses to continue, because continuing a moved
/// result would skip or repeat an element. A page that returns the last
/// edges carries no cursor: the answer is over.
pub fn page_of(
    edges: &[KnowledgeEdge],
    cursor: Option<&str>,
    page_size: usize,
) -> Result<QueryPage, CursorError> {
    if page_size == 0 {
        return Err(CursorError::Malformed);
    }
    let (keys, fingerprint) = order_of(edges);
    let by_key = |wanted: &str| edges.iter().find(|edge| &edge.key() == wanted);
    let start = match cursor {
        None => 0,
        Some(text) => {
            let (pinned, after) = decode_cursor(text)?;
            if pinned != fingerprint {
                return Err(CursorError::Moved);
            }
            // The first key strictly after the last one the previous
            // page returned: the same element is never returned twice.
            match keys.iter().position(|key| key.as_str() > after.as_str()) {
                Some(position) => position,
                None => return Ok(QueryPage { edges: Vec::new(), next_cursor: None }),
            }
        }
    };
    let page_keys = &keys[start..(start + page_size).min(keys.len())];
    let mut page_edges = Vec::with_capacity(page_keys.len());
    for key in page_keys {
        let edge = by_key(key).ok_or(CursorError::Moved)?;
        page_edges.push(edge.clone());
    }
    let next_cursor = if start + page_size < keys.len() {
        Some(encode_cursor(&fingerprint, page_keys.last().expect("page keys are not empty")))
    } else {
        None
    };
    Ok(QueryPage {
        edges: page_edges,
        next_cursor,
    })
}

/// What the authorization of the edges of an answer decided.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EdgeAuthorization {
    /// The edges that passed and travel in the answer.
    pub admitted: Vec<KnowledgeEdge>,
    /// How many edges were held back because their authorization did
    /// not allow them. The count is declared; the edges are not.
    pub withheld: usize,
}

/// Authorizes every edge of a walk result BEFORE anything is returned.
///
/// The decision is asked once per edge, with the edge in the caller's
/// hands: an edge whose decision is not an allowance is held back and
/// only counted. Every edge the answer carries passed its own check —
/// authorizing the question was never enough.
pub fn authorize_edges<F>(edges: Vec<KnowledgeEdge>, mut allowed: F) -> EdgeAuthorization
where
    F: FnMut(&KnowledgeEdge) -> bool,
{
    let mut decision = EdgeAuthorization::default();
    for edge in edges {
        if allowed(&edge) {
            decision.admitted.push(edge);
        } else {
            decision.withheld += 1;
        }
    }
    decision
}

/// The coverage dimension: what the walk covered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CoverageDimension {
    /// The state of the measurement.
    pub state: DimensionState,
    /// How many edges the walk returned for the question, before the
    /// authorization held any back.
    pub edges_seen: usize,
    /// How many nodes the walk reached, the root not included.
    pub nodes_reached: usize,
    /// Whether the walk saw the subject the question names at all. A
    /// subject the projected graph does not hold is measured over an
    /// empty frontier: nothing is claimed about the world beyond the
    /// projection.
    pub subject_projected: bool,
    /// Where the answer came from.
    pub sources: Vec<KnowledgeSource>,
    /// What the measurement covered.
    pub coverage: KnowledgeCoverage,
}

/// The authenticity dimension: of every edge the answer returns, does
/// the evidence that supports it hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AuthenticityDimension {
    /// The state of the measurement.
    pub state: DimensionState,
    /// How many of the returned edges carry a support that was read
    /// and verifies.
    pub accredited_edges: usize,
    /// How many of the returned edges carry a support that was read
    /// and does not verify, or no support at all. These edges travel
    /// as the claims they are.
    pub unaccredited_edges: usize,
    /// The returned edges whose support could not be read: the
    /// question is open for them, and they are not counted either way.
    pub unread_edges: usize,
    /// Where the answer came from.
    pub sources: Vec<KnowledgeSource>,
    /// What the measurement covered.
    pub coverage: KnowledgeCoverage,
}

/// One contradiction the supports declared: the same producer identity,
/// under the same external identity, holding two different contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct EvidenceContradiction {
    /// The producer that said both things.
    pub producer: String,
    /// The external identity the producer gave both deliveries.
    pub external_id: String,
    /// The identities of the records that disagree.
    pub records: Vec<String>,
    /// The content digests the records hold, one per record.
    pub digests: Vec<String>,
}

/// The contradiction dimension: what the verified supports the answer
/// read say about the same fact.
///
/// Only VERIFIED records contradict: an unverified claim disagrees with
/// nothing, and a verification that failed on its own does not
/// establish a contradiction between contents. A check over part of the
/// supports is a partial answer, never a clean one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ContradictionDimension {
    /// The state of the measurement.
    pub state: DimensionState,
    /// The contradictions that were found, when the check ran.
    pub contradictions: Vec<EvidenceContradiction>,
    /// Where the answer came from.
    pub sources: Vec<KnowledgeSource>,
    /// What the measurement covered.
    pub coverage: KnowledgeCoverage,
}

/// The freshness dimension: when the supports the answer read were
/// observed, and whose validity has ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FreshnessDimension {
    /// The state of the measurement.
    pub state: DimensionState,
    /// The earliest observation among the supports read, when any was
    /// read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_observed_at: Option<DateTime<Utc>>,
    /// The latest observation among the supports read, when any was
    /// read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest_observed_at: Option<DateTime<Utc>>,
    /// How many of the supports read stopped being true before the
    /// moment the answer was computed.
    pub expired_supports: usize,
    /// How many of the returned edges' supports were not read, and so
    /// say nothing about freshness either way.
    pub unread_supports: usize,
    /// Where the answer came from.
    pub sources: Vec<KnowledgeSource>,
    /// What the measurement covered.
    pub coverage: KnowledgeCoverage,
}

/// The read-set dimension: the manifest of what the query itself read.
///
/// The manifest is the query's own statement about itself, and it is
/// always whole about that: every read it made is stamped, and what it
/// did NOT read (the withheld edges, the unread supports) is declared by
/// the other dimensions, never silently absent here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ReadSetDimension {
    /// The state of the measurement.
    pub state: DimensionState,
    /// The manifest of the reads: the evidence the answer read, by
    /// digest, and the relations it walked, by their support.
    pub read_set: ReadSet,
    /// Where the answer came from.
    pub sources: Vec<KnowledgeSource>,
    /// What the measurement covered.
    pub coverage: KnowledgeCoverage,
}

/// The separated knowledge of one bounded query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct KnowledgeReport {
    /// The version of this contract.
    pub version: String,
    /// What the walk covered.
    pub coverage: CoverageDimension,
    /// Whether the returned edges' supports hold.
    pub authenticity: AuthenticityDimension,
    /// What the verified supports contradict.
    pub contradiction: ContradictionDimension,
    /// When the supports were observed and whose validity ended.
    pub freshness: FreshnessDimension,
    /// The manifest of what the query read.
    pub read_set: ReadSetDimension,
}

/// The input of the support reads: the record of a support, when the
/// store held it.
pub type SupportRead = Option<EvidenceRecord>;

/// What the support reads of the returned edges produced.
#[derive(Debug, Clone, Default)]
pub struct SupportReads {
    /// The records that were read, keyed by the identity the edge
    /// names.
    pub records: Vec<(String, EvidenceRecord)>,
    /// The identities the edges name that the store did not hold.
    pub absent: Vec<String>,
    /// The identities that could not be read at all: the store did
    /// not answer for them.
    pub unread: Vec<String>,
    /// The identities the edges name that several records hold: a
    /// historical citation naming only the content digest, when more
    /// than one record of the subject holds that digest. It was read,
    /// but it cannot be attributed to any one record -- and never to
    /// the most recent one by default.
    pub indeterminate: Vec<String>,
}

impl SupportReads {
    /// Whether the reads could not answer for anything.
    pub fn all_unread(&self) -> bool {
        self.records.is_empty()
            && self.absent.is_empty()
            && self.indeterminate.is_empty()
            && !self.unread.is_empty()
    }
}

/// The one temporal rule every view of an observation shares
/// (HSP-590): a validity that ends at `valid_to` is expired **at**
/// `valid_to` — the instant itself no longer counts as valid.
///
/// The runtime-observations API and this graph freshness dimension
/// both ask this question, and they must answer it identically: at
/// the exact expiry instant both views declare the support expired,
/// never one while the other still presents it as current. The
/// interval a validity covers is therefore `[valid_from, valid_to)`.
pub fn validity_expired(valid_to: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    valid_to <= now
}

/// The verdict of one support about the edge it backs.
fn support_verdict(record: &EvidenceRecord) -> bool {
    record.verification().proves()
}

/// Builds the five dimensions of an answer.
///
/// The `walk` says what the graph walk resolved: the trace detail it
/// declared (empty when the walk was whole), what it saw, whether the
/// subject is projected at all, and the moment of the walk. The
/// `supports` say what the support reads answered for the returned
/// edges. `now` is the moment the freshness is computed at. The
/// `read_set` is the manifest the caller recorded while reading.
pub fn knowledge_report(
    walk_trace_detail: Option<String>,
    edges_seen: usize,
    nodes_reached: usize,
    subject_projected: bool,
    walk_incomplete: bool,
    walk_unrun: bool,
    edges: &[KnowledgeEdge],
    supports: &SupportReads,
    read_set: ReadSet,
    now: DateTime<Utc>,
) -> KnowledgeReport {
    let graph_source = |detail| KnowledgeSource::graph(detail, now);
    let store_source = |detail| KnowledgeSource::evidence_store(detail, now);

    // COVERAGE: the walk is the measurement, and its receipt says how
    // it resolved. A walk that stopped at a limit covered the question
    // only in part: whatever it did not see stays open, and the absence
    // of an edge in what it did see is not the absence of the fact.
    let (coverage_state, coverage_coverage) = if walk_unrun {
        (
            DimensionState::Unknown,
            KnowledgeCoverage::Unmeasured,
        )
    } else if walk_incomplete {
        let mut missing = Vec::new();
        if let Some(detail) = &walk_trace_detail {
            missing.push(detail.clone());
        }
        missing.push("the edges the walk did not expand are not measured: an absent edge in this answer does not prove the absence of the relation".to_string());
        (
            DimensionState::Partial,
            KnowledgeCoverage::Partial { missing },
        )
    } else {
        (DimensionState::Measured, KnowledgeCoverage::Complete)
    };

    // AUTHENTICITY: every returned edge is weighed against the support
    // it names, when the support could be read. An edge that no read
    // answered for stays open: it is neither accredited nor refused.
    let mut accredited = 0usize;
    let mut unaccredited = 0usize;
    let mut unread_edges = 0usize;
    for edge in edges {
        let read_for_edge = supports
            .records
            .iter()
            .any(|(identity, _)| identity == &edge.evidence_id);
        let absent_for_edge = supports.absent.iter().any(|identity| identity == &edge.evidence_id);
        let indeterminate_for_edge = supports
            .indeterminate
            .iter()
            .any(|identity| identity == &edge.evidence_id);
        let unread_for_edge = supports.unread.iter().any(|identity| identity == &edge.evidence_id);
        if unread_for_edge {
            unread_edges += 1;
        } else {
            let holds = supports
                .records
                .iter()
                .any(|(identity, record)| identity == &edge.evidence_id && support_verdict(record));
            if absent_for_edge || indeterminate_for_edge || !read_for_edge || !holds {
                unaccredited += 1;
            } else {
                accredited += 1;
            }
        }
    }
    let mut authenticity_missing: Vec<String> = Vec::new();
    if !supports.unread.is_empty() {
        authenticity_missing.push(format!(
            "{} support(s) could not be read",
            supports.unread.len()
        ));
    }
    if !supports.indeterminate.is_empty() {
        authenticity_missing.push(format!(
            "{} support(s) name content held by several records and stay indeterminate: \
             no record is credited with them",
            supports.indeterminate.len()
        ));
    }
    let authenticity = AuthenticityDimension {
        state: if supports.all_unread() {
            DimensionState::Unknown
        } else if !supports.unread.is_empty() || !supports.indeterminate.is_empty() {
            DimensionState::Partial
        } else {
            DimensionState::Measured
        },
        accredited_edges: accredited,
        unaccredited_edges: unaccredited,
        unread_edges,
        sources: vec![store_source(if supports.unread.is_empty() {
            None
        } else {
            Some(format!(
                "{} support read(s) did not answer",
                supports.unread.len()
            ))
        })],
        coverage: if supports.all_unread() {
            KnowledgeCoverage::Unmeasured
        } else if authenticity_missing.is_empty() {
            KnowledgeCoverage::Complete
        } else {
            KnowledgeCoverage::Partial {
                missing: authenticity_missing,
            }
        },
    };

    // CONTRADICTION: the verified supports only, grouped by the
    // identity the producer gave its deliveries. Two verified records
    // under one identity holding two different contents is a
    // contradiction between facts; anything less is not.
    let mut by_identity: Vec<(String, String, Vec<&EvidenceRecord>)> = Vec::new();
    for (_, record) in &supports.records {
        if record.verification().status != VerificationStatus::Verified {
            continue;
        }
        let external = record.source().external_id.clone().unwrap_or_default();
        let producer = record.producer().id.clone();
        let entry = by_identity
            .iter_mut()
            .find(|(held_producer, held_external, _)| {
                held_producer == &producer && held_external == &external
            });
        match entry {
            Some((_, _, records)) => records.push(record),
            None => by_identity.push((producer, external, vec![record])),
        }
    }
    let mut contradictions = Vec::new();
    for (producer, external, records) in by_identity {
        let mut digests: Vec<String> = records
            .iter()
            .map(|record| record.content().digest.to_string())
            .collect();
        digests.sort();
        digests.dedup();
        if digests.len() > 1 {
            contradictions.push(EvidenceContradiction {
                producer,
                external_id: external,
                records: records.iter().map(|record| record.id().to_string()).collect(),
                digests,
            });
        }
    }
    contradictions.sort_by(|left, right| {
        left.producer
            .cmp(&right.producer)
            .then(left.external_id.cmp(&right.external_id))
    });
    let contradiction = ContradictionDimension {
        state: if supports.all_unread() {
            DimensionState::Unknown
        } else if supports.unread.is_empty() {
            DimensionState::Measured
        } else {
            DimensionState::Partial
        },
        contradictions,
        sources: vec![store_source(None)],
        coverage: if supports.all_unread() {
            KnowledgeCoverage::Unmeasured
        } else if supports.unread.is_empty() {
            KnowledgeCoverage::Complete
        } else {
            KnowledgeCoverage::Partial {
                missing: vec![format!(
                    "{} support(s) could not be read; a contradiction among them is not excluded",
                    supports.unread.len()
                )],
            }
        },
    };

    // FRESHNESS: the window the read supports were observed in, and
    // the ones whose validity ended. What was not read says nothing
    // about freshness either way.
    let mut observed: Vec<DateTime<Utc>> = supports
        .records
        .iter()
        .map(|(_, record)| record.observed_at())
        .collect();
    observed.sort();
    let expired = supports
        .records
        .iter()
        .filter(|(_, record)| matches!(record.valid_to(), Some(until) if validity_expired(until, now)))
        .count();
    let freshness = FreshnessDimension {
        state: if supports.all_unread() {
            DimensionState::Unknown
        } else if supports.unread.is_empty() {
            DimensionState::Measured
        } else {
            DimensionState::Partial
        },
        oldest_observed_at: observed.first().copied(),
        newest_observed_at: observed.last().copied(),
        expired_supports: expired,
        unread_supports: supports.unread.len(),
        sources: vec![store_source(None)],
        coverage: if supports.all_unread() {
            KnowledgeCoverage::Unmeasured
        } else if supports.unread.is_empty() {
            KnowledgeCoverage::Complete
        } else {
            KnowledgeCoverage::Partial {
                missing: vec![format!(
                    "{} support(s) could not be read; a fresh source does not turn a partial coverage into a whole one",
                    supports.unread.len()
                )],
            }
        },
    };

    // READ SET: the manifest of the query's own reads, whole about
    // itself.
    let read_set = ReadSetDimension {
        state: DimensionState::Measured,
        read_set,
        sources: vec![graph_source(None), store_source(None)],
        coverage: KnowledgeCoverage::Complete,
    };

    KnowledgeReport {
        version: KNOWLEDGE_REPORT_VERSION.to_string(),
        coverage: CoverageDimension {
            state: coverage_state,
            edges_seen,
            nodes_reached,
            subject_projected,
            sources: vec![graph_source(walk_trace_detail)],
            coverage: coverage_coverage,
        },
        authenticity,
        contradiction,
        freshness,
        read_set,
    }
}

/// The stamps the manifest records for one answer.
///
/// Every returned edge is stamped as a relation read by its support,
/// and every support record the answer read is stamped as an evidence
/// read by its digest.
pub fn read_set_of(edges: &[KnowledgeEdge], supports: &SupportReads) -> ReadSet {
    let mut read_set = ReadSet::empty();
    for edge in edges {
        read_set.read(ReadStamp::relation(&edge.key(), &edge.evidence_id));
    }
    for (identity, record) in &supports.records {
        let _ = identity;
        read_set.read(ReadStamp::evidence(
            record.id().as_str(),
            record.content().digest.to_string(),
        ));
    }
    read_set
}

/// Whether a verification is one that proves.
pub fn verification_proves(verification: &EvidenceVerification) -> bool {
    verification.proves()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::evidence::{EvidenceId, Producer, SourceRef};
    use crate::domain::graph::RelationType;
    use kernel::Hrn;

    fn tenant() -> Hrn {
        Hrn::from_string("hrn:hodei:artifacts:eu:acme:artifact/repo/sha256-abc").expect("an hrn")
    }

    fn edge(relation: RelationType, from: &str, to: &str, support: &str) -> KnowledgeEdge {
        KnowledgeEdge {
            relation: relation.as_str().to_string(),
            from: from.to_string(),
            to: to.to_string(),
            evidence_id: support.to_string(),
            observed_at: DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
                .expect("a timestamp")
                .with_timezone(&Utc),
        }
    }

    fn support_record(id: &str, verified: bool) -> EvidenceRecord {
        support_record_with_content(id, verified, "")
    }

    fn support_record_with_content(id: &str, verified: bool, content: &str) -> EvidenceRecord {
        let verification = if verified {
            crate::domain::evidence::EvidenceVerification::verified("dsse-chain")
        } else {
            crate::domain::evidence::EvidenceVerification::unverified()
        };
        EvidenceRecord::builder(EvidenceId::new(id.to_string()), tenant())
            .producer(Producer::new("connector", "pipelinek"))
            .source(SourceRef::by_external_id("acme/run-1"))
            .evidence_type(crate::domain::evidence::EvidenceType::Provenance)
            .content(crate::domain::content::ContentRef::by_digest(
                crate::domain::content::ContentDigest::sha256(content.to_string()),
            ))
            .verification(verification)
            .build()
    }

    fn reads(edges: &[KnowledgeEdge], built: &[EvidenceRecord], unread: &[&str]) -> SupportReads {
        let mut supports = SupportReads::default();
        for record in built {
            let identity = record.id().as_str().to_string();
            if edges.iter().any(|edge| edge.evidence_id == identity) {
                supports.records.push((identity, record.clone()));
            }
        }
        for identity in unread {
            supports.unread.push(identity.to_string());
        }
        supports
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-15T00:00:00Z")
            .expect("a timestamp")
            .with_timezone(&Utc)
    }

    /// A whole walk measures the coverage; a walk that stopped at a
    /// limit says partial and names what it did not cover; a question
    /// nobody walked is unknown, and not a zero.
    #[test]
    fn the_coverage_dimension_says_how_the_walk_resolved() {
        let whole = knowledge_report(
            None,
            3,
            2,
            true,
            false,
            false,
            &[],
            &SupportReads::default(),
            ReadSet::empty(),
            now(),
        );
        assert_eq!(whole.coverage.state, DimensionState::Measured);
        assert_eq!(whole.coverage.coverage, KnowledgeCoverage::Complete);

        let truncated = knowledge_report(
            Some("depth-limit".to_string()),
            3,
            2,
            true,
            true,
            false,
            &[],
            &SupportReads::default(),
            ReadSet::empty(),
            now(),
        );
        assert_eq!(truncated.coverage.state, DimensionState::Partial);
        let KnowledgeCoverage::Partial { missing } = &truncated.coverage.coverage else {
            panic!("a truncated walk declares what it did not cover");
        };
        assert!(missing.iter().any(|text| text.contains("depth-limit")));
        assert!(missing
            .iter()
            .any(|text| text.contains("does not prove the absence")));

        let unrun = knowledge_report(
            None,
            0,
            0,
            false,
            false,
            true,
            &[],
            &SupportReads::default(),
            ReadSet::empty(),
            now(),
        );
        assert_eq!(unrun.coverage.state, DimensionState::Unknown);
        assert_eq!(unrun.coverage.coverage, KnowledgeCoverage::Unmeasured);
    }

    /// An edge whose support verifies is accredited; an edge whose
    /// support is missing or unverified travels as a claim; an edge
    /// whose support could not be read stays open.
    #[test]
    fn the_authenticity_dimension_weighs_every_returned_edge() {
        let edges = vec![
            edge(RelationType::DescribedBy, "a", "b", "evd-verified"),
            edge(RelationType::DescribedBy, "a", "c", "evd-claim"),
            edge(RelationType::DescribedBy, "a", "d", "evd-missing"),
            edge(RelationType::DescribedBy, "a", "e", "evd-unread"),
        ];
        let supports = reads(
            &edges,
            &[
                support_record("evd-verified", true),
                support_record("evd-claim", false),
            ],
            &["evd-unread"],
        );
        let report = knowledge_report(
            None,
            4,
            4,
            true,
            false,
            false,
            &edges,
            &supports,
            ReadSet::empty(),
            now(),
        );
        assert_eq!(report.authenticity.state, DimensionState::Partial);
        assert_eq!(report.authenticity.accredited_edges, 1);
        assert_eq!(report.authenticity.unaccredited_edges, 2);
        assert_eq!(report.authenticity.unread_edges, 1);

        let all_read = knowledge_report(
            None,
            3,
            3,
            true,
            false,
            false,
            &edges[..3],
            &reads(
                &edges[..3],
                &[
                    support_record("evd-verified", true),
                    support_record("evd-claim", false),
                ],
                &[],
            ),
            ReadSet::empty(),
            now(),
        );
        assert_eq!(all_read.authenticity.state, DimensionState::Measured);
    }

    /// Two verified records under one producer identity holding two
    /// different contents contradict each other; an unverified claim
    /// disagrees with nothing.
    #[test]
    fn the_contradiction_dimension_only_counts_verified_disagreements() {
        let first = support_record_with_content("evd-1", true, "first");
        let second = support_record_with_content("evd-2", true, "second");
        let claim = support_record_with_content("evd-3", false, "third");
        let edges = vec![
            edge(RelationType::DescribedBy, "a", "b", "evd-1"),
            edge(RelationType::DescribedBy, "a", "c", "evd-2"),
            edge(RelationType::DescribedBy, "a", "d", "evd-3"),
        ];
        let supports = reads(&edges, &[first, second, claim], &[]);
        let report = knowledge_report(
            None,
            3,
            3,
            true,
            false,
            false,
            &edges,
            &supports,
            ReadSet::empty(),
            now(),
        );
        assert_eq!(report.contradiction.state, DimensionState::Measured);
        assert_eq!(report.contradiction.contradictions.len(), 1);
        let found = &report.contradiction.contradictions[0];
        assert_eq!(found.producer, "pipelinek");
        assert_eq!(found.records.len(), 2);
        assert_eq!(found.digests.len(), 2);

        // The same identity, the same content: no contradiction.
        let same = support_record("evd-1", true);
        let edges_two = vec![
            edge(RelationType::DescribedBy, "a", "b", "evd-1"),
            edge(RelationType::DescribedBy, "a", "c", "evd-2"),
        ];
        let supports_two = reads(&edges_two, &[same.clone(), same], &[]);
        let report_two = knowledge_report(
            None,
            2,
            2,
            true,
            false,
            false,
            &edges_two,
            &supports_two,
            ReadSet::empty(),
            now(),
        );
        assert!(report_two.contradiction.contradictions.is_empty());
    }

    /// The freshness dimension names the window of what was read, the
    /// expired supports, and what it could not read; the same records
    /// with an unread support read as partial, never as whole.
    #[test]
    fn the_freshness_dimension_says_what_was_read_and_what_was_not() {
        let edges = vec![edge(RelationType::DescribedBy, "a", "b", "evd-1")];
        let supports = reads(&edges, &[support_record("evd-1", true)], &[]);
        let report = knowledge_report(
            None,
            1,
            1,
            true,
            false,
            false,
            &edges,
            &supports,
            ReadSet::empty(),
            now(),
        );
        assert_eq!(report.freshness.state, DimensionState::Measured);
        assert_eq!(report.freshness.expired_supports, 0);
        assert_eq!(report.freshness.unread_supports, 0);

        let with_unread = knowledge_report(
            None,
            1,
            1,
            true,
            false,
            false,
            &edges,
            &reads(&edges, &[support_record("evd-1", true)], &["evd-x"]),
            ReadSet::empty(),
            now(),
        );
        assert_eq!(with_unread.freshness.state, DimensionState::Partial);
        assert_eq!(with_unread.freshness.unread_supports, 1);
    }

    /// The shared temporal rule (HSP-590): valid before `valid_to`,
    /// expired at `valid_to` itself and after it — the one answer
    /// both the graph freshness and the observations API give.
    #[test]
    fn the_shared_temporal_rule_expires_at_valid_to_not_after() {
        assert!(!validity_expired(now(), now() - chrono::Duration::seconds(1)));
        assert!(validity_expired(now(), now()), "the expiry instant itself is expired");
        assert!(validity_expired(now(), now() + chrono::Duration::seconds(1)));
    }

    /// At the exact expiry instant the graph freshness agrees with
    /// the observations API (HSP-590 AC2): `valid_to == now` already
    /// counts as an expired support.
    #[test]
    fn freshness_boundary_counts_expired_at_the_valid_to_instant() {
        let mut record = support_record("evd-1", true);
        record = EvidenceRecord::builder(record.id().clone(), tenant())
            .subjects(record.subject_refs().to_vec())
            .evidence_type(record.evidence_type().clone())
            .producer(record.producer().clone())
            .source(record.source().clone())
            .content(record.content().clone())
            .observed_at(record.observed_at())
            .valid_to(now())
            .verification(record.verification().clone())
            .build();
        let edges = vec![edge(RelationType::DescribedBy, "a", "b", "evd-1")];
        let report = knowledge_report(
            None,
            1,
            1,
            true,
            false,
            false,
            &edges,
            &reads(&edges, &[record], &[]),
            ReadSet::empty(),
            now(),
        );
        assert_eq!(
            report.freshness.expired_supports, 1,
            "valid_to == now must count as expired in the graph view"
        );
    }

    /// The manifest of an answer stamps every returned edge and every
    /// record it read, and the same reads give the same manifest.
    #[test]
    fn the_read_set_dimension_carries_the_manifest_of_the_reads() {
        let edges = vec![
            edge(RelationType::DescribedBy, "a", "b", "evd-1"),
            edge(RelationType::DescribedBy, "a", "c", "evd-2"),
        ];
        let supports = reads(
            &edges,
            &[support_record("evd-1", true), support_record("evd-2", true)],
            &[],
        );
        let manifest = read_set_of(&edges, &supports);
        let report = knowledge_report(
            None,
            2,
            2,
            true,
            false,
            false,
            &edges,
            &supports,
            manifest.clone(),
            now(),
        );
        assert_eq!(report.read_set.state, DimensionState::Measured);
        assert_eq!(report.read_set.coverage, KnowledgeCoverage::Complete);
        assert_eq!(report.read_set.read_set, manifest);
        assert_eq!(manifest.stamps.len(), 4);
    }

    /// The total order of an answer is stable, deduplicated, and its
    /// fingerprint pins the set: two pages of one answer carry the
    /// same fingerprint, and a cursor of another answer refuses.
    #[test]
    fn the_order_of_an_answer_is_total_and_pinned() {
        let edges = vec![
            edge(RelationType::DescribedBy, "a", "c", "evd-2"),
            edge(RelationType::DescribedBy, "a", "b", "evd-1"),
            edge(RelationType::DescribedBy, "a", "b", "evd-1"),
        ];
        let (keys, fingerprint) = order_of(&edges);
        assert_eq!(keys.len(), 2, "the same edge said twice is one");
        assert!(keys[0] < keys[1], "the order is sorted");
        let (_, again) = order_of(&edges);
        assert_eq!(fingerprint, again);
    }

    /// A query split in two pages covers EXACTLY what the whole query
    /// covers: no duplicates, no gaps, and the last page closes the
    /// answer.
    #[test]
    fn two_pages_cover_exactly_what_the_whole_query_covers() {
        let edges: Vec<KnowledgeEdge> = (0..5)
            .map(|index| {
                edge(
                    RelationType::DescribedBy,
                    "a",
                    &format!("n{index}"),
                    &format!("evd-{index}"),
                )
            })
            .collect();
        let whole: Vec<String> = {
            let (keys, _) = order_of(&edges);
            keys
        };

        let first = page_of(&edges, None, 3).expect("the first page resolves");
        assert_eq!(first.edges.len(), 3);
        let cursor = first.next_cursor.clone().expect("edges are left");
        let second = page_of(&edges, Some(&cursor), 3).expect("the second page resolves");
        let mut paged: Vec<String> = Vec::new();
        paged.extend(first.edges.iter().map(|edge| edge.key()));
        paged.extend(second.edges.iter().map(|edge| edge.key()));
        assert!(second.next_cursor.is_none(), "the answer is over");
        paged.sort();
        assert_eq!(paged, whole, "the pages cover the whole, once each");
    }

    /// A cursor of a moved result refuses instead of guessing: the
    /// set it pins is not the set of this answer.
    #[test]
    fn a_cursor_of_a_moved_result_refuses_to_continue() {
        let edges = vec![
            edge(RelationType::DescribedBy, "a", "b", "evd-1"),
            edge(RelationType::DescribedBy, "a", "c", "evd-2"),
        ];
        let first = page_of(&edges, None, 1).expect("the first page resolves");
        let cursor = first.next_cursor.expect("edges are left");
        // The world moved: an edge was added between the pages.
        let moved: Vec<KnowledgeEdge> = edges
            .iter()
            .cloned()
            .chain(std::iter::once(edge(
                RelationType::DescribedBy,
                "a",
                "d",
                "evd-3",
            )))
            .collect();
        assert_eq!(
            page_of(&moved, Some(&cursor), 1),
            Err(CursorError::Moved),
            "continuing a moved set would skip or repeat an element"
        );
        assert_eq!(page_of(&edges, Some("nonsense"), 1), Err(CursorError::Malformed));
    }

    /// The cursor round-trips through its text form.
    #[test]
    fn the_cursor_roundtrips_through_its_text_form() {
        let (fingerprint, last) = (
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
            "described_by|a|b|evd-1".to_string(),
        );
        let text = encode_cursor(&fingerprint, &last);
        assert!(!text.contains(' ') || text.split(' ').count() == 3);
        let (back_fingerprint, back_last) = decode_cursor(&text).expect("the cursor decodes");
        assert_eq!(back_fingerprint, fingerprint);
        assert_eq!(back_last, last);
    }

    /// A historical citation naming only a digest that several records
    /// hold stays indeterminate: no record is credited with the edge,
    /// the edge counts unaccredited, and the coverage declares it.
    #[test]
    fn an_indeterminate_citation_credits_no_record() {
        let edges = vec![edge(
            RelationType::DescribedBy,
            "a",
            "b",
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )];
        let mut supports = SupportReads::default();
        supports.indeterminate.push(edges[0].evidence_id.clone());
        // Both candidate records verified -- deliberately NOT read as
        // supports: crediting either would attribute the citation to
        // a record it does not name.
        let _candidates = [
            support_record("evd-newer", true),
            support_record("evd-older", true),
        ];
        let report = knowledge_report(
            None,
            1,
            1,
            true,
            false,
            false,
            &edges,
            &supports,
            ReadSet::empty(),
            now(),
        );
        assert_eq!(report.authenticity.accredited_edges, 0);
        assert_eq!(report.authenticity.unaccredited_edges, 1);
        assert_eq!(report.authenticity.state, DimensionState::Partial);
        let KnowledgeCoverage::Partial { missing } = &report.authenticity.coverage else {
            panic!("indeterminate supports declare partial coverage");
        };
        assert!(
            missing.iter().any(|text| text.contains("indeterminate")),
            "{missing:?}"
        );
    }

    /// Every returned edge passed its own authorization; the held
    /// back edges are counted and never returned.
    #[test]
    fn every_returned_edge_passed_its_own_authorization() {
        let edges = vec![
            edge(RelationType::DescribedBy, "a", "allowed-1", "evd-1"),
            edge(RelationType::DescribedBy, "a", "denied-1", "evd-2"),
            edge(RelationType::DescribedBy, "a", "allowed-2", "evd-3"),
        ];
        let decision = authorize_edges(edges.clone(), |edge| edge.to.starts_with("allowed"));
        assert_eq!(decision.admitted.len(), 2);
        assert_eq!(decision.withheld, 1);
        assert!(decision
            .admitted
            .iter()
            .all(|edge| edge.to.starts_with("allowed")));
    }
}
