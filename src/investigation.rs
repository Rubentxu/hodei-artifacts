//! The investigation, as the service serves it.
//!
//! The investigation is a **read**: it explains what the service knows
//! about a subject, and it does not change anything. There is no method
//! here that writes, and no method that decides: the report describes.
//!
//! # One policy, one decision
//!
//! The retriever of the domain authorizes the subject BEFORE it reads, and
//! every resource it brings with it. That authorization is the **same**
//! Cedar decision the HTTP boundary takes: the authorizer below asks the
//! same use case with the same action and the same verified context. Two
//! policies deciding about the same thing could disagree, and the one that
//! is more permissive would win by accident.
//!
//! # The model is optional
//!
//! The investigation the service serves is the one of the **tools**: the
//! facts the graph and the evidence give, with their citations, and the
//! uncertainties that are declared. There is no commercial API in the
//! request path, and a deployment without a model still answers.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hodei_authz::VerifiedContext;
use hodei_evidence::ports::{ContentStore, StoreError};
use hodei_hub::blob::BlobError;
use hodei_hub::blob::BlobStore;
use hodei_investigator::freshness::Freshness;
use hodei_investigator::investigator::{Investigation, InvestigationError};
use hodei_investigator::read_set::ReadSet;
use hodei_investigator::scope::RetrievalScope;

use hodei_authz::AuthorizationOutcome;
use hodei_investigator::scope::EvidenceReadAuthorizer;
use kernel::Hrn;

use crate::actions;
use crate::authorization::AuthorizeResourceUseCase;

/// An opaque citation lookup, bound to a subject and optional observed revisions.
#[derive(Debug, Clone, serde::Deserialize, utoipa::ToSchema)]
pub struct CitationRequest {
    /// The canonical artifact HRN, authorized independently of the citation id.
    pub subject: String,
    /// An evidence identifier, never interpreted as an artifact id or URL.
    pub evidence_id: String,
    /// The content digest observed in the report, when one was delivered.
    pub observed_digest: Option<String>,
    /// The graph cursor observed in the report; not a permission or freshness verdict.
    pub observed_graph_cursor: Option<u64>,
}

/// Whether this evidence currently supports a live relationship under the authorized subject.
///
/// The verdict comes from enumerating the live supports of the asserted
/// relationships that touch the subject, over the endpoints this reader
/// may read. It is never derived from a relation's scalar evidence: that
/// scalar names only the last writer and survives a withdrawal unchanged.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CitationSupportState {
    /// A complete enumeration found this evidence among the live supports of an asserted relationship whose endpoints this reader may read.
    Live,
    /// A complete enumeration found no live support for this evidence under the authorized subject over readable endpoints; only the historical record remains, and no withdrawn relationship is named.
    WithdrawnOnly,
    /// The live supports could not be enumerated completely for this reader, so no support verdict is claimed.
    Unknown,
}

/// Recorded document provenance, not a claim that its producer is trusted.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct CitationProvenance {
    /// The accepted evidence type.
    pub evidence_type: String,
    /// The kind of recorded producer.
    pub producer_kind: String,
    /// The producer identity in the accepted record.
    pub producer_id: String,
    /// The producer software version, not a feed or collector revision.
    pub producer_version: Option<String>,
    /// The immutable content address.
    pub digest: String,
    /// When the source was observed.
    pub observed_at: String,
    /// When the record was accepted.
    pub recorded_at: String,
    /// The recorded verification status, not a new verification.
    pub verification: String,
    /// The source reference, displayed as untrusted text only.
    pub external_id: Option<String>,
    /// The source URI, not an authorized link.
    pub uri: Option<String>,
}

/// Source observations kept separate from report read-set freshness.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct CitationSources {
    /// The feed revision, absent when there is no typed source contract.
    pub feed_revision: Option<String>,
    /// The collector revision, absent when it is not recorded.
    pub collector_revision: Option<String>,
    /// The observed graph delta cursor, not a completeness or lag verdict.
    pub projection_cursor: Option<u64>,
    /// The projection lag, absent without a comparable upstream frontier.
    pub projection_lag: Option<u64>,
}

/// A newly authorized, bounded, redacted view of the available citation material.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct CitationView {
    /// The authorized subject.
    pub subject: String,
    /// The opaque citation identity.
    pub evidence_id: String,
    /// `loaded`, `missing`, `undecodable`, `unavailable`, or `omitted_by_budget`.
    pub content_state: String,
    /// Available UTF-8 content after redaction; never executable HTML.
    pub text: Option<String>,
    /// Live or historical-only support under the authorized subject, or unknown when the enumeration is incomplete.
    pub support_state: CitationSupportState,
    /// Provenance only when a document belongs to the authorized subject/account.
    pub provenance: Option<CitationProvenance>,
    /// Explicit source observations and unknowns.
    pub sources: CitationSources,
    /// Limits of this read, including missing documents and bounded coverage.
    pub limits: Vec<String>,
}

/// The port of the investigation.
///
/// The context of the verified principal is part of the question, not of
/// the subject: the same subject is a different question for a different
/// principal, and the authorization depends on who asks.
#[async_trait]
pub trait InvestigationPort: Send + Sync {
    /// Resolves a citation after rechecking authorization and subject membership.
    ///
    /// Missing or inaccessible identifiers return the same absence. Implementations
    /// without a citation reader fail closed rather than inventing a document.
    async fn resolve_citation(
        &self,
        _context: &VerifiedContext,
        _scope: &RetrievalScope,
        _request: &CitationRequest,
    ) -> Result<Option<CitationView>, InvestigationError> {
        Err(InvestigationError::NoAnswer(
            "citation reader unavailable".to_string(),
        ))
    }

    /// Investigates a subject for a verified principal.
    async fn investigate(
        &self,
        investigation: &str,
        context: &VerifiedContext,
        scope: &RetrievalScope,
        question: &str,
        now: DateTime<Utc>,
    ) -> Result<Investigation, InvestigationError>;

    /// Says whether a delivered report still rests on the world.
    ///
    /// The manifest is the one of the report the client holds: the check
    /// is under demand, and the client is the one that says what it read.
    /// The answer is of three: still current, stale, or unknown.
    async fn freshness_of(
        &self,
        scope: &RetrievalScope,
        report: &ReadSet,
    ) -> Result<Freshness, InvestigationError>;
}

/// The authorizer of the reads, over Cedar.
///
/// It asks the **same** use case the HTTP boundary asks, with the same
/// action: the decision that opens the door is the decision that opened
/// it, and not a second one that could say something else.
///
/// A decision that could not be taken is not a permission: an authorizer
/// that fails closes, because a read that nobody could forbid is a read
/// that nobody could explain.
pub(crate) struct CedarReadAuthorizer {
    pub(crate) authorize_resource: Arc<AuthorizeResourceUseCase>,
    pub(crate) context: VerifiedContext,
}

#[async_trait]
impl EvidenceReadAuthorizer for CedarReadAuthorizer {
    async fn can_read(&self, _actor: &Hrn, resource: &Hrn) -> Result<(), String> {
        let outcome = self
            .authorize_resource
            .execute_canonical(self.context.clone(), actions::investigate(), resource)
            .map_err(|error| format!("the authorizer could not be asked: {error}"))?;
        match outcome {
            AuthorizationOutcome::Permit => Ok(()),
            AuthorizationOutcome::Deny(reason) => Err(format!("denied: {reason:?}")),
            AuthorizationOutcome::Indeterminate(reason) => {
                Err(format!("the authorizer could not decide: {reason:?}"))
            }
        }
    }
}

/// The content of the evidence, over the store of content of the service.
///
/// The evidence content is content-addressed, and the store of content of
/// the service is too: the digest of the evidence IS the address. What is
/// not there is not an error: the absence is the answer, and the
/// investigation declares it instead of inventing it.
///
/// The store of content is a **write** store, and this adapter does not
/// write: the investigation surface does not publish evidence, and a port
/// that pretends to write would be a way to write by accident.
pub struct CasContentStore {
    blobs: Arc<dyn BlobStore>,
}

impl CasContentStore {
    /// The content store over the store of content of the service.
    pub fn new(blobs: Arc<dyn BlobStore>) -> Self {
        Self { blobs }
    }
}

#[async_trait]
impl ContentStore for CasContentStore {
    async fn put(&self, _content: Vec<u8>) -> Result<hodei_evidence::ContentDigest, StoreError> {
        Err(StoreError::InvalidRecord(
            "the investigation surface does not publish content".to_string(),
        ))
    }

    async fn get(
        &self,
        digest: &hodei_evidence::ContentDigest,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        match self.blobs.get(digest).await {
            Ok(bytes) => Ok(Some(bytes)),
            // The content is not there: the absence is an answer, not a
            // failure.
            Err(BlobError::NotFound) => Ok(None),
            Err(error) => Err(StoreError::Unavailable(error.to_string())),
        }
    }

    async fn size(
        &self,
        digest: &hodei_evidence::ContentDigest,
    ) -> Result<Option<u64>, StoreError> {
        match self.blobs.length(digest).await {
            Ok(length) => Ok(Some(length)),
            Err(BlobError::NotFound) => Ok(None),
            Err(error) => Err(StoreError::Unavailable(error.to_string())),
        }
    }
}
