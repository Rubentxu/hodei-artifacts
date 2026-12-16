//! The investigation of the graph profile (HSP-314 F3c).
//!
//! The counterpart of the embedded `GraphInvestigation`: the same retriever
//! core, the same authorizer (the Cedar decision the HTTP boundary takes),
//! the same freshness verdict, over the Dgraph adapters. The graph facts, the
//! evidence and the delta history all come from the SAME alpha the rest of
//! the profile uses, and the content of the evidence from the content store
//! of the deployment.
//!
//! The composition is fail-closed twice. At boot, a missing port or an alpha
//! that does not answer stops the service instead of leaving the surface
//! answering as if there were nothing to find. At serving time, a store that
//! cannot answer is an error of the investigator (the handler answers `503`),
//! never an empty report.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hodei_authz::VerifiedContext;
use hodei_evidence::domain::delta::RelationDeltaLedger;
use hodei_evidence::ports::{ContentStore, EvidenceStore};
use hodei_evidence_storage::dgraph::graph::LiveSupports;
use hodei_evidence_storage::{
    DgraphDeltaLedger, DgraphEvidenceStore, DgraphGraphStore, DgraphProjectionFrontier,
};
use hodei_hub::blob::BlobStore;
use hodei_investigator::Investigator;
use hodei_investigator::freshness::Freshness;
use hodei_investigator::guard::CapabilityGuard;
use hodei_investigator::investigator::{Investigation, InvestigationError};
use hodei_investigator::read_set::ReadSet;
use hodei_investigator::scope::EvidenceReadAuthorizer;
use hodei_investigator::scope::RetrievalScope;
use hodei_investigator_storage::DgraphEvidenceRetriever;
use hodei_investigator_storage::freshness::LedgerFreshness;

use crate::app_state::AppState;
use crate::authorization::AuthorizeResourceUseCase;
use crate::config::{AppConfig, InvestigationConfig};
use crate::investigation::{
    CasContentStore, CedarReadAuthorizer, CitationProvenance, CitationRequest, CitationSources,
    CitationSupportState, CitationView, InvestigationPort,
};

/// The investigation over the Dgraph stores of the profile.
pub struct DgraphInvestigation {
    evidence: Arc<dyn EvidenceStore>,
    content: Arc<CasContentStore>,
    graph: Arc<DgraphGraphStore>,
    deltas: Arc<dyn RelationDeltaLedger>,
    authorize_resource: Arc<AuthorizeResourceUseCase>,
    limits: InvestigationConfig,
}

impl DgraphInvestigation {
    /// The investigation over the stores of the profile.
    pub fn new(
        evidence: Arc<dyn EvidenceStore>,
        content: Arc<CasContentStore>,
        graph: Arc<DgraphGraphStore>,
        deltas: Arc<dyn RelationDeltaLedger>,
        authorize_resource: Arc<AuthorizeResourceUseCase>,
        limits: InvestigationConfig,
    ) -> Self {
        Self {
            evidence,
            content,
            graph,
            deltas,
            authorize_resource,
            limits,
        }
    }

    /// Reads only the selected document, after its subject/account membership is known.
    async fn citation_content(
        &self,
        record: &hodei_evidence::domain::evidence::EvidenceRecord,
        max_bytes: u64,
    ) -> (String, Option<String>) {
        let digest = &record.content().digest;
        match self.content.size(digest).await {
            Ok(Some(size)) if size > max_bytes => return ("omitted_by_budget".into(), None),
            Ok(None) => return ("missing".into(), None),
            Err(_) => return ("unavailable".into(), None),
            Ok(Some(_)) => {}
        }
        match self.content.get(digest).await {
            Ok(Some(bytes)) => {
                if bytes.len() as u64 > max_bytes {
                    return ("omitted_by_budget".into(), None);
                }
                if hodei_evidence::ContentDigest::of_bytes(&bytes) != *digest {
                    return ("unavailable".into(), None);
                }
                match String::from_utf8(bytes) {
                    Ok(text) => (
                        "loaded".into(),
                        Some(hodei_investigator::redact::redact(&text)),
                    ),
                    Err(_) => ("undecodable".into(), None),
                }
            }
            Ok(None) => ("missing".into(), None),
            Err(_) => ("unavailable".into(), None),
        }
    }

    /// The tenant of the graph for a subject, or the reason there is none.
    fn the_tenant(&self, subject: &kernel::Hrn) -> Result<kernel::Hrn, InvestigationError> {
        self.limits.the_graph_tenant(subject).ok_or_else(|| {
            InvestigationError::NoAnswer(
                "the tenant of the graph is not a canonical HRN".to_string(),
            )
        })
    }
}

#[async_trait]
impl InvestigationPort for DgraphInvestigation {
    async fn resolve_citation(
        &self,
        context: &VerifiedContext,
        scope: &RetrievalScope,
        request: &CitationRequest,
    ) -> Result<Option<CitationView>, InvestigationError> {
        let tenant = self.the_tenant(&scope.subject)?;
        let authorizer = CedarReadAuthorizer {
            authorize_resource: self.authorize_resource.clone(),
            context: context.clone(),
        };
        if scope.crosses_accounts() || tenant.account_id() != scope.subject.account_id() {
            return Ok(None);
        }
        authorizer
            .can_read(&scope.actor, &scope.subject)
            .await
            .map_err(|_| InvestigationError::NotAuthorized {
                actor: scope.actor.to_string(),
                resource: scope.subject.to_string(),
            })?;
        let unavailable =
            |_: String| InvestigationError::NoAnswer("citation stores unavailable".into());
        let cursor = self.deltas.version_of(&tenant).await.map_err(unavailable)?;
        if request
            .observed_graph_cursor
            .is_some_and(|observed| observed != cursor)
        {
            return Err(InvestigationError::Stale(
                "the citation graph revision changed; investigate again".into(),
            ));
        }
        // Query through the account-scoped port, never a global opaque-id lookup.
        let records = self
            .evidence
            .evidence_of_subject(scope.subject.account_id(), &scope.subject)
            .await
            .map_err(|_| unavailable(String::new()))?;
        let record = records.into_iter().find(|record| {
            record.id().as_str() == request.evidence_id
                && record.tenant_hrn().account_id() == scope.subject.account_id()
                && record.subject_refs().contains(&scope.subject)
                && record
                    .subject_refs()
                    .iter()
                    .all(|subject| subject.account_id() == scope.subject.account_id())
        });
        if record.is_none() {
            return Ok(None);
        }
        let mut view = CitationView {
            subject: scope.subject.to_string(), evidence_id: request.evidence_id.clone(),
            content_state: "missing".into(), text: None, support_state: CitationSupportState::Unknown, provenance: None,
            sources: CitationSources {
                feed_revision: None, collector_revision: None, projection_cursor: Some(cursor), projection_lag: None,
            },
            limits: vec![
                "Feed and collector revisions and projection lag are unknown: no typed source contract supplies them.".into(),
                "The projection cursor is an observation, not read-set freshness, lag, CAS consistency or completeness.".into(),
                "Content is untrusted third-party text, redacted and bounded by the deployment byte budget.".into(),
                "Requirement links are unknown: this evidence contract exposes no accepted requirement mapping.".into(),
            ],
        };
        if request.observed_digest.is_none() {
            view.limits.push("The original document revision is unknown: no evidence digest was supplied; this is a current authorized document read, not the original snapshot.".into());
        }
        if let Some(record) = &record {
            let digest = record.content().digest.to_string();
            if request
                .observed_digest
                .as_ref()
                .is_some_and(|observed| observed != &digest)
            {
                return Err(InvestigationError::Stale(
                    "the citation content revision changed; investigate again".into(),
                ));
            }
            let redact = hodei_investigator::redact::redact;
            view.provenance = Some(CitationProvenance {
                evidence_type: record.evidence_type().to_string(),
                producer_kind: redact(&record.producer().kind),
                producer_id: redact(&record.producer().id),
                producer_version: record.producer().version.as_deref().map(redact),
                digest,
                observed_at: record.observed_at().to_rfc3339(),
                recorded_at: record.recorded_at().to_rfc3339(),
                verification: record.verification().status.to_string(),
                external_id: record.source().external_id.as_deref().map(redact),
                uri: record.source().uri.as_deref().map(redact),
            });
            let (state, text) = if self.limits.max_evidence == 0 {
                ("omitted_by_budget".into(), None)
            } else {
                self.citation_content(record, self.limits.max_bytes).await
            };
            view.content_state = state;
            view.text = text;
        }
        // The support verdict, inside the same CAS window as the record
        // and the cursor: a graph that moves under this read answers
        // 409 below, never a stale live support. Only asserted
        // relationships touching the authorized subject are enumerated,
        // and a support counts only when both of its endpoints may be
        // read by this principal; an endpoint this reader may not read
        // excludes the relationship without disclosing it. An
        // enumeration that cannot complete stays unknown.
        match self
            .graph
            .live_supports_for_subject(&tenant, &scope.subject, self.limits.max_relations)
            .await
        {
            Ok(LiveSupports::Complete(supports)) => {
                let mut readable: BTreeMap<String, bool> =
                    BTreeMap::from([(scope.subject.to_string(), true)]);
                let mut live = false;
                for support in &supports {
                    if support.evidence_id != request.evidence_id {
                        continue;
                    }
                    let mut endpoints_readable = true;
                    for endpoint in [&support.from, &support.to] {
                        let key = endpoint.to_string();
                        let allowed = match readable.get(&key) {
                            Some(allowed) => *allowed,
                            None => {
                                let allowed =
                                    authorizer.can_read(&scope.actor, endpoint).await.is_ok();
                                readable.insert(key, allowed);
                                allowed
                            }
                        };
                        if !allowed {
                            endpoints_readable = false;
                            break;
                        }
                    }
                    if endpoints_readable {
                        live = true;
                        break;
                    }
                }
                if live {
                    view.support_state = CitationSupportState::Live;
                    view.limits.push("Relationship support is live over asserted relationships whose endpoints this reader may read under the authorized subject; relationships touching endpoints this reader may not read are excluded without disclosure.".into());
                } else {
                    view.support_state = CitationSupportState::WithdrawnOnly;
                    view.limits.push("No live relationship support for this evidence was found under the authorized subject over endpoints this reader may read; any earlier support is historical only and no withdrawn relationship is named.".into());
                }
            }
            Ok(LiveSupports::Truncated) => {
                view.limits.push("Current relationship support is unknown: the bounded enumeration of live supports for this subject was incomplete, so no support verdict is claimed.".into());
            }
            Err(_) => {
                view.limits.push("Current relationship support is unknown: the live supports of this subject could not be enumerated.".into());
            }
        }
        let after = self.deltas.version_of(&tenant).await.map_err(unavailable)?;
        if cursor != after {
            return Err(InvestigationError::Stale(
                "the citation graph changed while being read".into(),
            ));
        }
        let current = self
            .evidence
            .evidence_of_subject(scope.subject.account_id(), &scope.subject)
            .await
            .map_err(|_| unavailable(String::new()))?;
        let current = current.into_iter().find(|candidate| {
            candidate.id().as_str() == request.evidence_id
                && candidate.tenant_hrn().account_id() == scope.subject.account_id()
                && candidate.subject_refs().contains(&scope.subject)
                && candidate
                    .subject_refs()
                    .iter()
                    .all(|subject| subject.account_id() == scope.subject.account_id())
        });
        if current != record {
            return Err(InvestigationError::Stale(
                "the citation record changed while being read".into(),
            ));
        }
        Ok(Some(view))
    }

    async fn investigate(
        &self,
        investigation: &str,
        context: &VerifiedContext,
        scope: &RetrievalScope,
        question: &str,
        now: DateTime<Utc>,
    ) -> Result<Investigation, InvestigationError> {
        let tenant = self.the_tenant(&scope.subject)?;
        // The authorizer carries the context of THIS request: the decision
        // is taken for the principal that asked, and not for whoever asked
        // last.
        let retriever = DgraphEvidenceRetriever::new(
            self.evidence.clone(),
            self.content.clone(),
            self.graph.clone(),
            self.deltas.clone(),
            Arc::new(CedarReadAuthorizer {
                authorize_resource: self.authorize_resource.clone(),
                context: context.clone(),
            }),
            tenant,
        );
        Investigator::without_a_model(Arc::new(retriever), CapabilityGuard::empty())
            .investigate_without_a_model(investigation, scope, question, now)
            .await
    }

    async fn freshness_of(
        &self,
        scope: &RetrievalScope,
        report: &ReadSet,
    ) -> Result<Freshness, InvestigationError> {
        // The tenant is the one of the account of the subject, and the
        // checker asks ONLY that tenant.
        let tenant = self.the_tenant(&scope.subject)?;
        let checker = LedgerFreshness::new(self.evidence.clone(), self.deltas.clone(), tenant);
        Ok(checker.freshness_of(report, &scope.subject).await)
    }
}

/// Wires the investigation of the graph profile.
///
/// Fail-closed: the content store and the authorizer must already be in the
/// state, and the evidence store and the delta frontier are opened through
/// the versioned schema guard of the alpha. Any of them missing stops the
/// boot; none degrades to an investigation that finds nothing.
pub async fn wire_graph_investigation(
    state: AppState,
    config: &AppConfig,
    graph: &crate::profile::GraphAuthority,
) -> Result<AppState, Box<dyn std::error::Error + Send + Sync>> {
    let content: Arc<dyn BlobStore> = state.content_store.clone().ok_or(
        "the investigation of the graph profile needs the content store of the deployment",
    )?;
    let evidence = Arc::new(
        DgraphEvidenceStore::open(graph.client.clone())
            .await
            .map_err(|error| {
                format!("the evidence store of the investigation could not open: {error}")
            })?,
    );
    let frontier = Arc::new(
        DgraphProjectionFrontier::open(graph.client.clone(), graph.tenant.as_str())
            .await
            .map_err(|error| {
                format!("the delta history of the investigation could not open: {error}")
            })?,
    );
    let investigation = Arc::new(DgraphInvestigation::new(
        evidence,
        Arc::new(CasContentStore::new(content)),
        Arc::new(DgraphGraphStore::new(graph.client.clone())),
        Arc::new(DgraphDeltaLedger::new(frontier)),
        state.authorize_resource.clone(),
        config.investigation.clone(),
    ));
    Ok(state
        .with_investigation(investigation)
        .with_investigation_limits(config.investigation.clone()))
}
