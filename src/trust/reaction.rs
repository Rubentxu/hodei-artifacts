//! The complete reactive cycle in the real service: advisory comes in,
//! reevaluation runs, distribution blocks (HSP-137).
//!
//! The engine (`hodei-reactive`) and its domain adapters
//! (`PromotionDecisionRequester`, `DomainIntentExecutor`, the durable
//! outbox) existed and were tested, but only
//! lived in the tests of their crates. This module is the composition root
//! of that cycle: it connects them to the pieces the service already builds
//! (the graph, the catalog, the trust plane, the risk facts) and
//! adds the only thing that did not exist anywhere:
//!
//! - a **supported entry** for advisories that reuses the domain's
//!   projection (`hodei_risk::projection`) --not a new engine-- and dispatches
//!   the `VulnerabilityAccepted` through the planned path (intent->receipt);
//! - a **multi-account blast radius**: the crate's reader fixes a
//!   tenant at construction, and the service is multi-account, so here the
//!   tenant is resolved from the subject's account, with the SAME template
//!   (`investigation.graph_tenant_template`) that promotions and
//!   risks use. The authority remains the canonical HRN: an account does not
//!   read another's graph;
//! - the **real reevaluation context**: the reevaluation decides against
//!   the same capsule and the same risk facts that decided the original
//!   promotion. With an empty context every reevaluation would deny
//!   for its own gap and would strip concessions unrelated to the fact -- exactly what
//!   AC2 forbids;
//! - the **validity sweeps**: the concession expires (exhausted exception
//!   or superseded policy) and that is reevaluated, not discovered only
//!   when serving;
//! - **post-crash reconciliation**: the intents a `kill -9` left
//!   said are pursued with `resume` at startup, without repeating the effect
//!   whose receipt is already closed.
//!
//! # Why validity needs its own planners
//!
//! The engine closes the world once per effect key: an `applied` receipt
//! under an idempotency is never touched again, even if a new
//! event arrives (`runtime.rs`: suppression consults `applied_effects()`
//! by bare idempotency). That is right for duplicate delivery and
//! lethal for the passage of time: `PlannedExceptionExpiryReaction` fixes its
//! key at `decision:expired:{subject}`, and the second expiry of the same
//! subject would be suppressed forever. Here each sweep says a new event
//! by design --fresh identifier, fresh effect key-- when
//! there are new concessions to expire, and the pass identifier
//! is part of the name: a crash midway leaves the intents said and
//! `resume` pursues them; closed effects are suppressed, which is
//! exactly what AC3 asks for -- reconverge without duplicating receipts.
//!
//! What this module deliberately does NOT do: it decides nothing. The decision
//! is made by `PromotionService` with the active policy; here only
//! the facts are said, reevaluations are requested and expirations are
//! pursued.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use kernel::Hrn;
use serde::Serialize;

use hodei_catalog::{GrantSweepRow, GrantSweepSource, TrustLedger};
use hodei_evidence::application::capsule::CapsuleAssembler;
use hodei_evidence::application::projector::evidence_hrn;
use hodei_evidence::domain::graph::{GraphChangeSet, GraphNode, NodeKind};
use hodei_evidence::ports::graph::{GraphReadLimits, GraphWriter};
use hodei_evidence::standards::inventory::read_cyclonedx_17;
use hodei_evidence::{ContentDigest, EvidenceId, RelationDeltaScan};
use hodei_graph_client::GraphClient;
use hodei_reactive::behavior::{BehaviorError, GuardOutcome};
use hodei_reactive::events::{Event, EventKind, Subscription};
use hodei_reactive::intent::{
    Intent, IntentExecutor, IntentOrigin, IntentOutbox, IntentScan, IntentStatusSource, Plan,
    PlanningBehavior, ReadScope,
};
use hodei_reactive::reactions::{
    BlastRadiusSource, DecisionRequester, DomainIntentExecutor, ImpactedSubject,
    PlannedVulnerabilityReaction, ReasonCode, SecurityCaseSink,
};
use hodei_reactive::runtime::{DispatchReport, ExecutionStore, ReactiveRuntime};
use hodei_risk::osv::read_osv;
use hodei_risk::projection::{project, vulnerability_hrn};
use hodei_risk_storage::BlastRadiusReader;
use hodei_risk_storage::dgraph_cases::DgraphSecurityCaseStore;
use hodei_risk_storage::dgraph_view::{DgraphBlastRadius, DgraphImpactView};
use hodei_risk_storage::impact_view::ImpactMaterializer;
use hodei_risk_storage::subject_risk::RiskFactsReader;
use hodei_trust_policy::PromotionService;
use hodei_trust_policy::context::TrustContext;
use hodei_trust_policy::ports::DecisionStore;
use hodei_trust_policy_storage::reactions::{PromotionDecisionRequester, TrustContextSource};
use hodei_trust_policy_storage::{DgraphDecisionStore, DgraphIntentStore, DgraphTrustStore};

use crate::config::InvestigationConfig;
use crate::evidence::EvidenceReader;
use crate::risk_facts::to_trust_facts;
use crate::trust::promotion::{TRUSTED_DISTRIBUTION, TrustPlane, TrustedChannelTargets};

/// Why the cycle could not traverse a stretch.
///
/// The failure is a value: the input is provoked by a client (a malformed
/// document, an account foreign to the graph) and a panic in the server
/// thread is not an honest response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReactorError {
    /// The advisory or the inventory is not a document this service reads.
    BadRequest(String),
    /// A dependency (graph, ledger, database) did not answer.
    Unavailable(String),
}

impl std::fmt::Display for ReactorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadRequest(reason) => write!(formatter, "the request is not readable: {reason}"),
            Self::Unavailable(reason) => {
                write!(formatter, "the reactive cycle could not run: {reason}")
            }
        }
    }
}

impl std::error::Error for ReactorError {}

/// What the cycle says about one advisory it just admitted.
///
/// `admitted_at_wall` and `elapsed_millis` are the admission stamp the SLO
/// needs: the moment the event entered and what the admission itself cost.
/// The time from admission to the first blocked pull is measured by the
/// reader of this answer, against the real serving path.
#[derive(Debug, Clone, Serialize)]
pub struct AdvisoryAdmission {
    /// The advisory as the graph names it (its canonical HRN).
    pub advisory: String,
    /// The event that carries it: deterministic, so a redelivery is the
    /// same event and the cycle says so instead of pretending twice.
    pub event_id: String,
    /// Whether this exact event had already run.
    pub duplicate: bool,
    /// The behaviours the event ran.
    pub behaviors_ran: usize,
    /// The receipts the cycle closed, applied or suppressed.
    pub receipts: usize,
    /// The chain was cut by the budget, and this is why.
    pub cut: Option<String>,
    /// Wall clock of the admission, for the reader's measurement.
    pub admitted_at_wall: DateTime<Utc>,
    /// Millis the admission itself spent inside the cycle.
    pub elapsed_millis: u128,
}

/// What a sweep touched.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct SweepCounters {
    /// Concessions whose validity was exhausted and were reevaluated.
    pub expired_reevaluated: usize,
    /// Concessions whose policy version is no longer the active one.
    pub superseded_reevaluated: usize,
    /// Concessions renewed: the reevaluation granted them again.
    pub regenerated: usize,
    /// Passes that were already said: the sweep does not repeat effects.
    pub already_said: usize,
}

/// The composition's tenant stamped on the intents.
///
/// It is not an account identity: the cycle's multi-account authority is
/// the subject's HRN, which the blast radius and the decision requester
/// validate on every call. The mark exists because the intent's contract
/// demands it (an intent without an owner is not reconciled), and the
/// executor checks it against the composition it serves.
const COMPOSITION_MARK: &str = "hodei";

/// The cap on subjects a single drift event can name.
///
/// A sweep that found more leaves the rest for the next one: saying
/// a thousand intents in one event is no more honest than saying them in two
/// passes, and the engine's budget has to stay roomy for the
/// chain each subject triggers.
const MAX_DRIFT_SUBJECTS: usize = 1024;

/// The cap on delta rows a reconciliation pass reads.
const MAX_RECONCILE_DELTAS: usize = 512;

/// The cap on concessions a validity-sweep pass reads.
const MAX_SWEEP_GRANTS: usize = 4096;

/// The blast radius of the service: the tenant of every question comes
/// from the subject's own account and region, through the same template
/// the promotion and the risk facts already use.
///
/// The crate's own reader binds one tenant at construction and its
/// contract refuses any other account — which is right for it and too
/// narrow for a multi-account service. This adapter does not widen that
/// contract: it resolves the tenant per event, with exactly the authority
/// the crate asserts (a canonical HRN whose account must own the
/// advisory), and delegates the walk itself to the crate, unchanged.
pub struct GraphBlastRadius {
    graph: Arc<dyn BlastRadiusReader>,
    limits: InvestigationConfig,
}

impl GraphBlastRadius {
    /// The radius over the graph and the template of the composition.
    pub fn new(graph: Arc<dyn BlastRadiusReader>, limits: InvestigationConfig) -> Self {
        Self { graph, limits }
    }
}

#[async_trait::async_trait]
impl BlastRadiusSource for GraphBlastRadius {
    async fn impacted(
        &self,
        account: &str,
        advisory: &str,
    ) -> Result<Vec<ImpactedSubject>, String> {
        let Some(vulnerability) = Hrn::from_string(advisory) else {
            return Err(format!("the advisory {advisory} is not a canonical HRN"));
        };
        // The same identity rule the crate enforces, kept verbatim: the
        // event's account claim has to match the advisory's own account,
        // and a request without an account is a closed door.
        if account.trim().is_empty() {
            return Err("the request does not say which account it belongs to".to_string());
        }
        if account != vulnerability.account_id() {
            return Err(format!(
                "the request names account {account} and the advisory belongs to {}",
                vulnerability.account_id()
            ));
        }
        let Some(tenant) = self.limits.the_graph_tenant(&vulnerability) else {
            return Err("the tenant template does not name an HRN".to_string());
        };

        let radius = self
            .graph
            .blast_radius_of(&tenant, &vulnerability)
            .await
            .map_err(|error| error.to_string())?;

        Ok(radius
            .depths
            .into_iter()
            // Only subjects below the component decide: the entry at
            // depth zero is a fact about the artifact, not the subject
            // of a concession.
            .filter(|entry| entry.depth >= 1)
            .map(|entry| ImpactedSubject {
                subject: entry.subject,
                deployment: entry.deployments.first().cloned(),
                depth: entry.depth,
            })
            .collect())
    }
}

/// The context of the reevaluation: the real one.
///
/// It assembles the capsule from the evidence that exists and the risk
/// facts from the impact graph, exactly the way the promotion endpoint
/// does — because a reevaluation that decided with a thinner context
/// than the decision it replaces would deny for its own holes, and would
/// revoke concessions a CVE never touched.
pub struct ContextFromEvidence {
    evidence: Arc<dyn EvidenceReader>,
    risk_facts: Arc<dyn RiskFactsReader>,
    limits: InvestigationConfig,
}

impl ContextFromEvidence {
    /// The source over the service's readers.
    pub fn new(
        evidence: Arc<dyn EvidenceReader>,
        risk_facts: Arc<dyn RiskFactsReader>,
        limits: InvestigationConfig,
    ) -> Self {
        Self {
            evidence,
            risk_facts,
            limits,
        }
    }
}

#[async_trait::async_trait]
impl TrustContextSource for ContextFromEvidence {
    async fn context_of(
        &self,
        subject: &str,
        _critical_reachable: u32,
        at: DateTime<Utc>,
    ) -> Result<TrustContext, String> {
        let Some(subject_hrn) = Hrn::from_string(subject) else {
            return Err(format!("the subject {subject} is not a canonical HRN"));
        };
        let account = subject_hrn.account_id();
        let digest = digest_of_subject(&subject_hrn)?;

        let records = self
            .evidence
            .evidence_of_subject(account, &subject_hrn)
            .await
            .map_err(|error| error.to_string())?;
        let capsule = CapsuleAssembler::new().assemble(&subject_hrn, &records, at);

        // The facts of the risk come from the graph — including the
        // advisory that triggered this reevaluation, which was projected
        // before the event was said and which the reconciliation pass
        // materializes into the view (HSP-134 left that seam open;
        // closing it here is what makes AC2's "no revokes a concession
        // nobody touched" checkable instead of lucky). The count the
        // reaction carries is NOT used to fabricate the facts: the graph
        // is the authority, and an answer that cannot be measured stays
        // UNKNOWN, which is what makes the policy refuse rather than
        // pretend.
        let facts = match self.limits.the_graph_tenant(&subject_hrn) {
            Some(tenant) => self
                .risk_facts
                .risk_facts(&tenant, &subject_hrn)
                .await
                .map_err(|error| error.to_string())?,
            None => hodei_risk_storage::subject_risk::SubjectFacts::unknown(),
        };

        Ok(TrustContext::builder(&capsule)
            .with_digest(digest)
            .with_risk(to_trust_facts(&facts))
            .assembled_at(at)
            .build())
    }
}

/// The digest a subject HRN names: `artifact/<repo>/<alg>-<hex>`.
fn digest_of_subject(subject: &Hrn) -> Result<String, String> {
    let resource = subject.resource_id();
    let tail = resource
        .rsplit('/')
        .next()
        .ok_or_else(|| format!("the subject {subject} names no digest"))?;
    let (algorithm, value) = tail
        .split_once('-')
        .ok_or_else(|| format!("the subject {subject} names no algorithm-digest"))?;
    Ok(format!("{algorithm}:{value}"))
}

/// An identifier safe for a record id and for an event name.
///
/// The HRNs of the cycle are full of `:` and `/`, and a raw HRN inside an
/// id would either fail to store or collide with the parser of another
/// component. The sanitization is lossy on purpose: the name of the event
/// only has to be unique for its inputs, and the full HRN travels inside
/// the payload, where it is read back whole.
fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|character| match character {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' => character,
            _ => '.',
        })
        .collect()
}

/// The planned reevaluation of a concession whose validity lapsed.
///
/// It is the local twin of `PlannedExceptionExpiryReaction` and it
/// cannot be that planner: its effect key is fixed in the subject
/// (`decision:expired:{subject}`) and the engine closes the world once
/// per key, so the second expiry of a subject would never reevaluate
/// again. Here the key carries the pass: the same pass says nothing
/// twice — its execution record already exists — and a new lapse says
/// what it has to say. The reason stays `ExceptionExpired` because that
/// is the truth the decision trail records: the validity the concession
/// carried is done.
pub struct PlannedGrantExpiryReaction;

#[async_trait::async_trait]
impl PlanningBehavior for PlannedGrantExpiryReaction {
    fn name(&self) -> &str {
        "grant_expiry"
    }

    fn subscription(&self) -> Subscription {
        Subscription::to(EventKind::ExceptionExpired)
    }

    fn guard(&self, event: &Event) -> GuardOutcome {
        let named = event
            .payload
            .get("subject")
            .and_then(|value| value.as_str())
            .is_some_and(|subject| !subject.trim().is_empty());
        let passed = event
            .payload
            .get("pass")
            .and_then(|value| value.as_str())
            .is_some_and(|pass| !pass.trim().is_empty());
        if named && passed {
            GuardOutcome::Pass
        } else {
            GuardOutcome::Skip("the event names no subject and no pass".to_string())
        }
    }

    async fn plan(&self, event: &Event, scope: &ReadScope) -> Result<Plan, BehaviorError> {
        let Some(subject) = event
            .payload
            .get("subject")
            .and_then(|value| value.as_str())
        else {
            return Ok(Plan::default());
        };
        // The subject must be a canonical HRN or the requester will
        // refuse it at the account split: refuse it here, where the
        // reason can be named.
        if Hrn::from_string(subject).is_none() {
            return Err(BehaviorError::permanent(format!(
                "the lapse names {subject}, which is not a canonical HRN"
            )));
        }
        let pass = event
            .payload
            .get("pass")
            .and_then(|value| value.as_str())
            .unwrap_or_default();
        Ok(Plan {
            intents: vec![Intent::new(
                IntentOrigin::of(self.name(), event, &scope.origin.causation),
                scope.tenant.clone(),
                "decision_reevaluation",
                format!("decision:expired:{subject}:{pass}"),
                scope.origin.event_id.clone(),
                serde_json::json!({
                    "subject": subject,
                    "reason": ReasonCode::ExceptionExpired,
                    "at": scope.at.to_rfc3339(),
                    // Versioned optional metadata; older intents still execute,
                    // but cannot renew a grant without their original snapshot.
                    "grant_fence": { "version": 1, "snapshot": event.payload.get("renewal_fences").and_then(|fences| fences.get(subject)).cloned() },
                }),
            )],
            events: Vec::new(),
        })
    }
}

/// The planned reevaluation of a concession whose policy version is no
/// longer the active one.
///
/// Same reasoning as the expiry planner and the same trap to avoid: the
/// effect key carries the version being drifted to, so one drift is said
/// once and a later drift says itself again. The subjects travel in the
/// event itself: which concessions lapsed under which version is a
/// question for the ledger, and this half of the cycle reads the event
/// rather than reaching back into the catalog.
pub struct PlannedPolicyDriftReaction;

#[async_trait::async_trait]
impl PlanningBehavior for PlannedPolicyDriftReaction {
    fn name(&self) -> &str {
        "policy_drift"
    }

    fn subscription(&self) -> Subscription {
        Subscription::to(EventKind::VulnerabilityAccepted)
    }

    fn guard(&self, event: &Event) -> GuardOutcome {
        // The version is what makes the drift new, and the subjects are
        // what it reaches; an event without either is not this
        // behaviour's to answer.
        let named = event
            .payload
            .get("policy_version")
            .and_then(|value| value.as_str())
            .is_some_and(|version| !version.trim().is_empty());
        let reaches = event
            .payload
            .get("subjects")
            .and_then(|value| value.as_array())
            .is_some_and(|subjects| !subjects.is_empty());
        if named && reaches {
            GuardOutcome::Pass
        } else {
            GuardOutcome::Skip("the event names no policy version and no subjects".to_string())
        }
    }

    async fn plan(&self, event: &Event, scope: &ReadScope) -> Result<Plan, BehaviorError> {
        let Some(version) = event
            .payload
            .get("policy_version")
            .and_then(|value| value.as_str())
        else {
            return Ok(Plan::default());
        };
        let Some(subjects) = event
            .payload
            .get("subjects")
            .and_then(|value| value.as_array())
        else {
            return Ok(Plan::default());
        };
        let mut intents = Vec::new();
        for entry in subjects.iter().take(MAX_DRIFT_SUBJECTS) {
            let Some(subject) = entry.as_str() else {
                continue;
            };
            if Hrn::from_string(subject).is_none() {
                return Err(BehaviorError::permanent(format!(
                    "the drift names {subject}, which is not a canonical HRN"
                )));
            }
            intents.push(Intent::new(
                IntentOrigin::of(self.name(), event, &scope.origin.causation),
                scope.tenant.clone(),
                "decision_reevaluation",
                format!("decision:drift:{subject}:{version}"),
                scope.origin.event_id.clone(),
                serde_json::json!({
                    "subject": subject,
                    // The truth of a drift is a lapsed validity under a
                    // superseded policy: the engine's reason vocabulary
                    // says exactly that.
                    "reason": ReasonCode::ExceptionExpired,
                    "at": scope.at.to_rfc3339(),
                    // Versioned optional metadata; older intents still execute,
                    // but cannot renew a grant without their original snapshot.
                    "grant_fence": { "version": 1, "snapshot": event.payload.get("renewal_fences").and_then(|fences| fences.get(subject)).cloned() },
                }),
            ));
        }
        Ok(Plan {
            intents,
            events: Vec::new(),
        })
    }
}

/// The cycle itself: the runtime, its durable outbox, and the sweeps
/// that keep the concessions honest after the admission that opened
/// them.
///
/// One instance serves every account: the tenant of the composition
/// marks the intents, and the account of every subject is read from the
/// subject HRN itself. A concession is never reevaluated against another
/// account's graph: both the radius and the requester enforce it.
pub struct VulnerabilityReactor {
    runtime: ReactiveRuntime,
    graph: Arc<dyn GraphWriter>,
    view: Arc<dyn ImpactMaterializer>,
    deltas: Arc<dyn RelationDeltaScan>,
    grants: Arc<dyn GrantSweepSource>,
    plane: Arc<TrustPlane>,
    decisions: Arc<dyn DecisionStore>,
    ledger: Arc<dyn TrustLedger>,
    limits: InvestigationConfig,
    /// The read side of the outbox, when the store has one (HSP-323).
    status: Option<Arc<dyn IntentStatusSource>>,
    inventory_writer: Option<InventoryWriter>,
}

struct InventoryWriter {
    records: Arc<dyn hodei_evidence::ports::EvidenceStore>,
    blobs: Arc<dyn hodei_hub::BlobStore>,
}

impl InventoryWriter {
    async fn persist(
        &self,
        tenant: &Hrn,
        subject: &Hrn,
        document: &str,
        at: DateTime<Utc>,
    ) -> Result<(), ReactorError> {
        use hodei_evidence::domain::evidence::{
            EvidenceRecord, EvidenceType, EvidenceVerification, InventoryScope, Normalization,
            Producer, SourceRef,
        };
        use hodei_evidence::standards::inventory::{
            CYCLONEDX_NORMALIZER_VERSION, read_cyclonedx_compositions,
        };
        let inventory = read_cyclonedx_17(document)
            .map_err(|error| ReactorError::BadRequest(error.to_string()))?;
        let subject_reference = inventory
            .subject
            .ok_or_else(|| ReactorError::BadRequest("inventory has no subject".into()))?
            .reference;
        let scope = InventoryScope {
            subject_reference,
            compositions: read_cyclonedx_compositions(document)
                .map_err(|error| ReactorError::BadRequest(error.to_string()))?,
        };
        let digest = ContentDigest::of_bytes(document.as_bytes());
        let key = serde_json::to_vec(&(
            tenant.to_string(),
            subject.to_string(),
            digest.to_string(),
            CYCLONEDX_NORMALIZER_VERSION,
        ))
        .map_err(|error| ReactorError::Unavailable(error.to_string()))?;
        let id = EvidenceId::new(format!(
            "inventory-reading-{}",
            ContentDigest::of_bytes(&key).value
        ));
        let matches = |record: &EvidenceRecord| {
            record.tenant_hrn() == tenant
                && record.subject_refs() == [subject.clone()]
                && record.content().digest == digest
                && record.evidence_type() == &EvidenceType::Sbom
                && record.inventory_scope() == Some(&scope)
                && record.producer() == &Producer::new("service", "advisory-inventory")
                && record.source().external_id.as_deref() == Some(id.as_str())
                && record.verification() == &EvidenceVerification::unverified()
                && record.normalization().normalizer == "cyclonedx"
                && record.normalization().version == CYCLONEDX_NORMALIZER_VERSION
        };
        let stored_digest = self
            .blobs
            .put(document.as_bytes())
            .await
            .map_err(|error| ReactorError::Unavailable(error.to_string()))?;
        if stored_digest != digest {
            return Err(ReactorError::Unavailable(
                "inventory content digest mismatch".into(),
            ));
        }
        if let Some(record) = self
            .records
            .get(&id)
            .await
            .map_err(|error| ReactorError::Unavailable(error.to_string()))?
        {
            return if matches(&record) {
                Ok(())
            } else {
                Err(ReactorError::Unavailable(
                    "inventory reading identity conflict".into(),
                ))
            };
        }
        let record = EvidenceRecord::builder(id.clone(), tenant.clone())
            .subjects(vec![subject.clone()])
            .evidence_type(EvidenceType::Sbom)
            .producer(Producer::new("service", "advisory-inventory"))
            .source(SourceRef::by_external_id(id.to_string()))
            .content(hodei_evidence::ContentRef::by_digest(digest.clone()))
            .observed_at(at)
            .recorded_at(at)
            .verification(EvidenceVerification::unverified())
            .normalization(Normalization::new(
                "cyclonedx",
                CYCLONEDX_NORMALIZER_VERSION,
            ))
            .inventory_scope(scope.clone())
            .build();
        match self.records.put(record).await {
            Ok(_) => Ok(()),
            Err(error) => match self.records.get(&id).await {
                Ok(Some(record)) if matches(&record) => Ok(()),
                _ => Err(ReactorError::Unavailable(error.to_string())),
            },
        }
    }
}

/// Everything the cycle touches, as ports.
///
/// The cycle depends on these and on no engine: the embedded engine and
/// the graph authority both fill them in, and a test fills them with
/// whatever it wants to break. The case sink is already resolved for the
/// account of each advisory (see [`PerTenantCaseSink`]), because the
/// crate's own sink contract carries no tenant.
pub struct ReactorPorts {
    /// Where the projection of an admitted advisory is written.
    pub graph: Arc<dyn GraphWriter>,
    /// How far an advisory reaches in that graph.
    pub blast_radius: Arc<dyn BlastRadiusReader>,
    /// The materialized impact view the cycle keeps current.
    pub view: Arc<dyn ImpactMaterializer>,
    /// The deltas of every tenant, for the reconciliation pass.
    pub deltas: Arc<dyn RelationDeltaScan>,
    /// The concessions the validity sweep looks at.
    pub grants: Arc<dyn GrantSweepSource>,
    /// The record of what the runtime already executed.
    pub execution: Arc<dyn ExecutionStore>,
    /// The durable outbox of intents.
    pub outbox: Arc<dyn IntentOutbox>,
    /// Where the security case of an advisory is opened.
    pub cases: Arc<dyn SecurityCaseSink>,
    /// The decisions the requester reads and writes.
    pub decisions: Arc<dyn DecisionStore>,
    /// The trust plane the promotion endpoint also uses.
    pub plane: Arc<TrustPlane>,
    /// The book of concessions.
    pub ledger: Arc<dyn TrustLedger>,
    /// The evidence of a subject.
    pub evidence: Arc<dyn EvidenceReader>,
    /// The risk facts of a subject.
    pub risk_facts: Arc<dyn RiskFactsReader>,
    /// The tenant template and the limits of the investigation.
    pub limits: InvestigationConfig,
}

/// Opens the case store of one tenant.
type CaseSinkOpener = Box<dyn Fn(&Hrn) -> Arc<dyn SecurityCaseSink> + Send + Sync>;

/// The security case store of each account, resolved from the advisory.
///
/// The sink contract of the reactive crate says `open_or_update(advisory,
/// impacted, now)` and names no tenant, while a case store of the graph
/// authority is bound to one account at construction. The advisory is a
/// canonical HRN whose account owns it, and the tenant template of the
/// composition turns that account into the graph tenant, exactly as the
/// blast radius does: so the tenant is derived here, from the same
/// authority, and the store of that tenant is built once and reused. The
/// stores themselves keep refusing a subject outside their account.
pub struct PerTenantCaseSink {
    limits: InvestigationConfig,
    open: CaseSinkOpener,
    stores: Mutex<BTreeMap<String, Arc<dyn SecurityCaseSink>>>,
}

impl PerTenantCaseSink {
    /// The sink that builds the store of a tenant with `open` the first
    /// time that tenant is seen.
    pub fn new(
        limits: InvestigationConfig,
        open: impl Fn(&Hrn) -> Arc<dyn SecurityCaseSink> + Send + Sync + 'static,
    ) -> Self {
        Self {
            limits,
            open: Box::new(open),
            stores: Mutex::new(BTreeMap::new()),
        }
    }

    /// The store of the tenant the advisory belongs to.
    fn store_of(&self, advisory: &str) -> Result<Arc<dyn SecurityCaseSink>, String> {
        let Some(advisory_hrn) = Hrn::from_string(advisory) else {
            return Err(format!("the advisory {advisory} is not a canonical HRN"));
        };
        let Some(tenant) = self.limits.the_graph_tenant(&advisory_hrn) else {
            return Err("the tenant template does not name an HRN".to_string());
        };
        let mut stores = self
            .stores
            .lock()
            .map_err(|_| "the case store registry is poisoned".to_string())?;
        Ok(stores
            .entry(tenant.to_string())
            .or_insert_with(|| (self.open)(&tenant))
            .clone())
    }
}

#[async_trait::async_trait]
impl SecurityCaseSink for PerTenantCaseSink {
    async fn open_or_update(
        &self,
        advisory: &str,
        impacted: &[ImpactedSubject],
        now: DateTime<Utc>,
    ) -> Result<String, String> {
        self.store_of(advisory)?
            .open_or_update(advisory, impacted, now)
            .await
    }
}

/// What the graph authority needs to host the cycle: the connection, the
/// namespace the frontier lives under, and the stores of trust the
/// profile already opened.
pub struct DgraphReactorParts {
    /// The connected, schema-validated client.
    pub client: Arc<GraphClient>,
    /// The tenant namespace of the projection frontier.
    pub namespace: String,
    /// The book of concessions, also read by the validity sweep.
    pub trust: Arc<DgraphTrustStore>,
    /// The store of promotion decisions.
    pub decisions: Arc<DgraphDecisionStore>,
    /// The trust plane the promotion endpoint also uses.
    pub plane: Arc<TrustPlane>,
    /// The evidence of a subject.
    pub evidence: Arc<dyn EvidenceReader>,
    /// The risk facts of a subject.
    pub risk_facts: Arc<dyn RiskFactsReader>,
    /// The tenant template and the limits of the investigation.
    pub limits: InvestigationConfig,
}

impl VulnerabilityReactor {
    /// Builds the cycle over ports.
    ///
    /// Nothing here invents a decision: the policy registry and the
    /// store of decisions are shared with the plane the promotion
    /// endpoint uses — the registry is handles over the same inner
    /// state, so a policy activated later is seen by both halves. The
    /// service cannot be cloned, so the reactor builds its own over
    /// them.
    pub fn from_ports(ports: ReactorPorts) -> Self {
        let ReactorPorts {
            graph,
            blast_radius,
            view,
            deltas,
            grants,
            execution,
            outbox,
            cases,
            decisions,
            plane,
            ledger,
            evidence,
            risk_facts,
            limits,
        } = ports;
        let requester_service = Arc::new(PromotionService::new(
            decisions.clone(),
            Arc::new(TrustedChannelTargets),
            plane.policies(),
        ));
        let radius = Arc::new(GraphBlastRadius::new(blast_radius, limits.clone()));
        let contexts: Arc<dyn TrustContextSource> = Arc::new(ContextFromEvidence::new(
            evidence,
            risk_facts,
            limits.clone(),
        ));
        let requester: Arc<dyn DecisionRequester> = Arc::new(
            PromotionDecisionRequester::new(
                requester_service,
                decisions.clone(),
                contexts,
                plane.policy_id().to_string(),
                TRUSTED_DISTRIBUTION,
                "reactor",
            )
            .with_ledger(ledger.clone()),
        );
        let executor: Arc<dyn IntentExecutor> = Arc::new(DomainIntentExecutor::new(
            COMPOSITION_MARK,
            cases,
            requester,
        ));

        let mut runtime =
            ReactiveRuntime::new(execution, Default::default()).with_tenant(COMPOSITION_MARK);
        runtime.with_outbox(outbox);
        runtime.register_planned(
            Arc::new(PlannedVulnerabilityReaction::new(radius)),
            executor.clone(),
        );
        runtime.register_planned(Arc::new(PlannedGrantExpiryReaction), executor.clone());
        runtime.register_planned(Arc::new(PlannedPolicyDriftReaction), executor);

        Self {
            runtime,
            graph,
            view,
            deltas,
            grants,
            plane,
            decisions,
            ledger,
            limits,
            status: None,
            inventory_writer: None,
        }
    }

    /// Enables durable inventory evidence through the existing stores.
    pub fn with_inventory_writer(
        mut self,
        records: Arc<dyn hodei_evidence::ports::EvidenceStore>,
        blobs: Arc<dyn hodei_hub::BlobStore>,
    ) -> Self {
        self.inventory_writer = Some(InventoryWriter { records, blobs });
        self
    }

    /// Gives the cycle the read side of its outbox.
    ///
    /// It is separate from [`ReactorPorts`] so a composition that has no
    /// readable outbox stays valid: the status route then answers `501`.
    pub fn with_status_source(mut self, source: Arc<dyn IntentStatusSource>) -> Self {
        self.status = Some(source);
        self
    }

    /// Reads at most `limit` intents of every tenant, or `None` when the
    /// outbox of this composition cannot be read.
    ///
    /// The rows are NOT filtered by owner here: the caller does it with
    /// [`intent_owner_account`].
    pub async fn scan_intents(&self, limit: usize) -> Option<Result<IntentScan, String>> {
        match &self.status {
            Some(source) => Some(source.scan_intents(limit).await),
            None => None,
        }
    }

    /// Builds the cycle over the graph authority.
    ///
    /// The same composition as the embedded one with the Dgraph adapters
    /// of every port. The case store is bound to an account at
    /// construction, so a sink resolves the account of each advisory and
    /// opens the store of that tenant on first use.
    ///
    /// # Errors
    ///
    /// [`ReactorError::Unavailable`] when the frontier or the intent
    /// store cannot open: a cycle without its durable outbox would lose
    /// what a crash leaves behind.
    pub async fn over_dgraph(parts: DgraphReactorParts) -> Result<Self, ReactorError> {
        let ledger: Arc<dyn TrustLedger> = parts.trust.clone();
        Self::over_dgraph_with_ledger(parts, ledger).await
    }

    /// Builds the cycle over the graph authority, writing the concessions
    /// through `ledger` instead of the bare store.
    ///
    /// The serving path reads the book through a cache that sweeps its
    /// entries on every write that passes through it; a revocation the
    /// reactor wrote around that cache would stay admitted until the
    /// entry expires. The profile hands the SAME ledger the service
    /// serves from; the validity sweep still reads the bare store.
    ///
    /// # Errors
    ///
    /// The same as [`Self::over_dgraph`].
    pub async fn over_dgraph_with_ledger(
        parts: DgraphReactorParts,
        ledger: Arc<dyn TrustLedger>,
    ) -> Result<Self, ReactorError> {
        let DgraphReactorParts {
            client,
            namespace,
            trust,
            decisions,
            plane,
            evidence,
            risk_facts,
            limits,
        } = parts;
        let graph = Arc::new(hodei_evidence_storage::DgraphGraphStore::new(
            client.clone(),
        ));
        let frontier = Arc::new(
            hodei_evidence_storage::DgraphProjectionFrontier::open(client.clone(), &namespace)
                .await
                .map_err(|error| ReactorError::Unavailable(error.to_string()))?,
        );
        let view = Arc::new(DgraphImpactView::new(
            client.clone(),
            graph.clone(),
            frontier.clone(),
        ));
        let deltas = Arc::new(hodei_evidence_storage::DgraphDeltaLedger::new(frontier));
        let intents = Arc::new(
            DgraphIntentStore::open(client.clone())
                .await
                .map_err(|error| ReactorError::Unavailable(error.to_string()))?,
        );
        let status_source: Arc<dyn IntentStatusSource> = intents.clone();
        let case_client = client.clone();
        let cases = Arc::new(PerTenantCaseSink::new(limits.clone(), move |tenant| {
            Arc::new(DgraphSecurityCaseStore::new(
                case_client.clone(),
                tenant.clone(),
            ))
        }));
        Ok(Self::from_ports(ReactorPorts {
            graph: graph.clone(),
            blast_radius: Arc::new(DgraphBlastRadius::new(graph, GraphReadLimits::probe())),
            view,
            deltas,
            grants: trust.clone(),
            execution: intents.clone(),
            outbox: intents,
            cases,
            decisions,
            plane,
            ledger,
            evidence,
            risk_facts,
            limits,
        })
        .with_status_source(status_source))
    }

    /// Admits one OSV advisory and runs the cycle.
    ///
    /// The inventory travels with the advisory when the caller has it:
    /// the projection of the domain (`hodei_risk::projection::project`)
    /// is what writes components and the `affected_by` edge into the
    /// graph, and the advisory alone against an already-projected
    /// inventory still finds its subjects. The entry does not
    /// re-implement the matching: it feeds the same pure projection the
    /// crates use.
    ///
    /// The changeset carries its cause — the event that will be said —
    /// and that is what makes the graph emit the deltas the impact view
    /// reads: a projection without cause is the rebuild's shape, and the
    /// live graph does not talk about it.
    pub async fn admit_advisory(
        &self,
        account: &str,
        region: &str,
        repository: &str,
        digest: &ContentDigest,
        advisory_document: &str,
        inventory_document: Option<&str>,
    ) -> Result<AdvisoryAdmission, ReactorError> {
        let started = std::time::Instant::now();
        let at = Utc::now();

        let advisory = read_osv(advisory_document)
            .map_err(|error| ReactorError::BadRequest(error.to_string()))?;
        let subject = crate::trust::hrn::artifact_hrn(region, account, repository, digest);
        let tenant = self.limits.the_graph_tenant(&subject).ok_or_else(|| {
            ReactorError::BadRequest("the tenant template does not name an HRN".to_string())
        })?;
        let advisory_hrn = vulnerability_hrn(&tenant, &advisory.id);

        // The evidence that supports every node this admission writes.
        // It is deterministic on the document: the same advisory
        // ingested twice is the same evidence and the same graph, not a
        // new observation nobody asked for.
        let evidence_id = EvidenceId::new(format!(
            "advisory-{}",
            ContentDigest::of_bytes(advisory_document.as_bytes()).value
        ));
        // The event is the cause of the projection and the name of the
        // cycle: one name for the same fact, said by both halves of it.
        let event_id = format!(
            "evt-cve-{}-{}",
            sanitize(&tenant.to_string()),
            sanitize(&advisory_hrn.to_string())
        );

        let changes = match inventory_document {
            Some(document) => {
                let inventory = read_cyclonedx_17(document)
                    .map_err(|error| ReactorError::BadRequest(error.to_string()))?;
                project(
                    &tenant,
                    &subject,
                    &inventory,
                    Some(&advisory),
                    evidence_id.clone(),
                    at,
                )
            }
            None => {
                // Without an inventory the only facts this admission
                // vouches for are the advisory and the evidence that
                // says it. The components and the edges to them belong
                // to the inventory that projected them, and this entry
                // does not invent them — and does not draw an
                // `affected_by` edge either, because the graph would
                // (rightly) refuse to credit a relation nobody
                // observed.
                GraphChangeSet::empty()
                    .with_node(GraphNode::new(
                        evidence_hrn(&tenant, &evidence_id),
                        tenant.clone(),
                        NodeKind::Evidence,
                        at,
                    ))
                    .with_node(GraphNode::new(
                        advisory_hrn.clone(),
                        tenant.clone(),
                        NodeKind::Vulnerability,
                        at,
                    ))
            }
        };
        if inventory_document.is_some() && self.inventory_writer.is_none() {
            return Err(ReactorError::Unavailable(
                "inventory evidence persistence is not wired".into(),
            ));
        }
        let publication_cause = inventory_document.map(|document| {
            format!(
                "{event_id}:{}",
                ContentDigest::of_bytes(document.as_bytes()).value
            )
        });
        if let Some(cause) = publication_cause.as_deref() {
            // A durable pending publication blocks new snapshots and advances
            // the same guard that rejects snapshots already in flight.
            self.ledger
                .invalidate_snapshot(account, repository, digest, cause, at)
                .await
                .map_err(|error| ReactorError::Unavailable(error.to_string()))?;
        }
        self.graph
            .apply(changes.with_cause(event_id.clone()))
            .await
            .map_err(|error| ReactorError::Unavailable(error.to_string()))?;

        // The view is the authority of the reevaluation's context, and
        // the graph just said the relation that reaches the subject. A
        // reevaluation against a lagging — or simply absent — route for
        // this advisory would answer UNKNOWN, and the policy would
        // refuse by the gap, not by the CVE. Materialize THIS advisory
        // first: the delta reconciliation cannot do it (a new advisory
        // has no route to invalidate), and `rebuild_advisory` is the
        // crate's own idempotent primitive — it walks the graph and
        // stamps the watermark at the version the ledger has reached,
        // which is exactly what makes the view current for the
        // context. The crash in the middle leaves the route one pass
        // behind; the next admission or the sweep rebuilds it.
        self.view
            .rebuild_advisory(&tenant, &advisory_hrn)
            .await
            .map_err(|error| ReactorError::Unavailable(error.to_string()))?;

        let event = Event::new(
            event_id,
            EventKind::VulnerabilityAccepted,
            serde_json::json!({
                "advisory": advisory_hrn.to_string(),
                "account": account,
            }),
            at,
        );
        let event_id = event.id.clone();

        let report = self
            .runtime
            .dispatch_planned(event, at)
            .await
            .map_err(|error| ReactorError::Unavailable(error.to_string()))?;
        if !report.is_complete() {
            return Err(ReactorError::Unavailable(
                "the security reaction did not complete".into(),
            ));
        }
        // The security reaction must finish before the evidence write can
        // block or be cancelled. Failed evidence storage is still reported.
        let inventory_result =
            if let (Some(writer), Some(document)) = (&self.inventory_writer, inventory_document) {
                writer.persist(&tenant, &subject, document, at).await
            } else {
                Ok(())
            };
        if inventory_result.is_err() {
            self.ledger
                .revoke_digest(
                    account,
                    repository,
                    digest,
                    "reactor",
                    "inventory evidence persistence failed",
                    at,
                )
                .await
                .map_err(|error| {
                    ReactorError::Unavailable(format!(
                        "inventory evidence failed and the safety revocation failed: {error}"
                    ))
                })?;
        }
        inventory_result?;
        if let Some(cause) = publication_cause.as_deref() {
            self.ledger
                .publish_snapshot(account, repository, digest, cause, at)
                .await
                .map_err(|error| ReactorError::Unavailable(error.to_string()))?;
        }

        Ok(AdvisoryAdmission {
            advisory: advisory_hrn.to_string(),
            duplicate: !report.duplicates.is_empty(),
            event_id,
            behaviors_ran: report.executions.len(),
            receipts: report.applied.len() + report.suppressed.len(),
            cut: report.cut,
            admitted_at_wall: at,
            elapsed_millis: started.elapsed().as_millis(),
        })
    }

    /// Reconciles what a crash left behind: pending intents and claimed
    /// ones whose lease died. An effect with a closed receipt is not
    /// touched again — the receipt says what is true.
    pub async fn resume(&self, now: DateTime<Utc>) -> Result<DispatchReport, ReactorError> {
        self.runtime
            .resume(now)
            .await
            .map_err(|error| ReactorError::Unavailable(error.to_string()))
    }

    /// Sweeps the concessions whose validity ended: the exception or the
    /// evidence behind them expired, or the policy that granted them is
    /// no longer the active one.
    ///
    /// The serving path already refuses a stale concession (HSP-135):
    /// the sweep is not what protects the wire, it is what makes the
    /// truth reevaluated — a new decision on the current policy and
    /// facts. The denial is enforced by the requester itself: a
    /// reevaluation that refuses revokes the concession it supersedes.
    /// The concession the reevaluation wants to KEEP is renewed here,
    /// because the requester knows the subject and the ledger does not
    /// name a repository: the sweep holds the row, and the row is where
    /// the repository, the digest and the horizon of the old concession
    /// live. Renewal is one grant for one digest — this path never
    /// widens what a concession already covered.
    pub async fn sweep_stale_grants(
        &self,
        now: DateTime<Utc>,
    ) -> Result<SweepCounters, ReactorError> {
        let rows = self
            .grants
            .unrevoked_grants(MAX_SWEEP_GRANTS)
            .await
            .map_err(|error| ReactorError::Unavailable(error.to_string()))?;

        // The version that decides is per account: each account's grants
        // drift against the policy of that account, never another's.
        let mut active_by_account: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut counters = SweepCounters::default();
        // Concessions whose own horizon lapsed, grouped by subject.
        let mut lapsed: BTreeMap<String, Vec<&GrantSweepRow>> = BTreeMap::new();
        // Concessions decided under a version that is no longer active,
        // grouped by account: the drift event is per account and
        // version.
        let mut drifted: BTreeMap<String, Vec<&GrantSweepRow>> = BTreeMap::new();

        for row in &rows {
            let Some(subject) = row.subject.as_deref() else {
                // A concession without the validity contract belongs to
                // a subject this cycle cannot name: the serving path
                // hides it, and there is no HRN to reevaluate.
                continue;
            };
            if Hrn::from_string(subject).is_none() {
                continue;
            }
            if row.valid_until.is_some_and(|until| until <= now) {
                lapsed.entry(subject.to_string()).or_default().push(row);
            } else {
                if !active_by_account.contains_key(&row.account) {
                    let version = self.plane.active_policy_version_for(&row.account).await;
                    active_by_account.insert(row.account.clone(), version);
                }
                let active = active_by_account
                    .get(&row.account)
                    .and_then(Option::as_deref);
                if active.is_some_and(|version| row.policy_version.as_deref() != Some(version)) {
                    drifted.entry(row.account.clone()).or_default().push(row);
                }
            }
        }

        for (subject, rows) in lapsed {
            let fences = self.capture_renewal_fences(&rows).await?;
            // The pass is the rounded minute: a sweep every minute says
            // each lapse once, and a redelivered pass finds its own
            // execution record and does nothing. The effect key carries
            // the same pass, which is what lets a LATER lapse of the
            // same subject be said again (see the module note).
            let pass = (now.timestamp() / 60).to_string();
            let event = Event::new(
                format!("evt-expiry-{}-{pass}", sanitize(&subject)),
                EventKind::ExceptionExpired,
                serde_json::json!({ "subject": subject, "pass": pass, "renewal_fences": fences }),
                now,
            );
            let report = self
                .runtime
                .dispatch_planned(event, now)
                .await
                .map_err(|error| ReactorError::Unavailable(error.to_string()))?;
            if !report.is_complete() {
                return Err(ReactorError::Unavailable(
                    "the renewal reaction is incomplete".into(),
                ));
            }
            if report.duplicates.is_empty() {
                counters.expired_reevaluated += 1;
            } else {
                counters.already_said += 1;
            }
            self.renew_concessions(&rows, &report, now, &mut counters)
                .await?;
        }

        {
            for (account, rows) in drifted {
                let fences = self.capture_renewal_fences(&rows).await?;
                let Some(version) = active_by_account.get(&account).cloned().flatten() else {
                    continue;
                };
                let subjects: BTreeSet<String> = rows
                    .iter()
                    .filter_map(|row| row.subject.clone())
                    .take(MAX_DRIFT_SUBJECTS)
                    .collect();
                if subjects.is_empty() {
                    continue;
                }
                // The set the version is said for is part of the name:
                // the same set says the same event and runs once; a
                // subject that went stale in a later pass makes a new
                // set, and a later pass of the same complete set is the
                // same pass again.
                let joined: Vec<&str> = subjects.iter().map(String::as_str).collect();
                let set_digest = ContentDigest::of_bytes(joined.join("\n").as_bytes()).value;
                let event = Event::new(
                    format!(
                        "evt-drift-{}-{}-{set_digest}",
                        sanitize(&account),
                        sanitize(&version)
                    ),
                    EventKind::VulnerabilityAccepted,
                    serde_json::json!({
                        "policy_version": version,
                        "account": account,
                        "subjects": Vec::from_iter(subjects),
                        "renewal_fences": fences,
                    }),
                    now,
                );
                let report = self
                    .runtime
                    .dispatch_planned(event, now)
                    .await
                    .map_err(|error| ReactorError::Unavailable(error.to_string()))?;
                if !report.is_complete() {
                    return Err(ReactorError::Unavailable(
                        "the renewal reaction is incomplete".into(),
                    ));
                }
                if report.duplicates.is_empty() {
                    counters.superseded_reevaluated += 1;
                } else {
                    counters.already_said += 1;
                }
                self.renew_concessions(&rows, &report, now, &mut counters)
                    .await?;
            }
        }

        Ok(counters)
    }

    /// Gives a concession back to the decision that still wants it.
    ///
    /// It reads the newest decision of each swept subject — the one the
    /// dispatch that just ran wrote — and grants for it, with the
    /// horizon the plane computes. A subject whose newest decision is
    /// not a concession gets nothing: its old concession was already
    /// revoked by the requester, and inventing a grant here would be
    /// deciding, which this module does not do.
    async fn capture_renewal_fences(
        &self,
        rows: &[&GrantSweepRow],
    ) -> Result<BTreeMap<String, hodei_catalog::trust::GrantFence>, ReactorError> {
        let mut fences = BTreeMap::new();
        for row in rows {
            let Some(subject) = row.subject.as_deref() else {
                continue;
            };
            if fences.contains_key(subject) {
                continue;
            }
            let hrn = Hrn::from_string(subject).ok_or_else(|| {
                ReactorError::Unavailable("the grant subject cannot be read".into())
            })?;
            let text = digest_of_subject(&hrn).map_err(ReactorError::Unavailable)?;
            let (algorithm, value) = text.split_once(':').ok_or_else(|| {
                ReactorError::Unavailable("the subject digest cannot be read".into())
            })?;
            let digest = ContentDigest {
                algorithm: match algorithm {
                    "sha256" => hodei_evidence::DigestAlgorithm::Sha256,
                    "sha512" => hodei_evidence::DigestAlgorithm::Sha512,
                    _ => {
                        return Err(ReactorError::Unavailable(
                            "unsupported subject digest".into(),
                        ));
                    }
                },
                value: value.into(),
            };
            let fence = self
                .ledger
                .grant_fence(&row.account, &row.repository, &digest)
                .await
                .map_err(|error| ReactorError::Unavailable(error.to_string()))?;
            fences.insert(subject.into(), fence);
        }
        Ok(fences)
    }

    async fn renew_concessions(
        &self,
        rows: &[&GrantSweepRow],
        report: &DispatchReport,
        now: DateTime<Utc>,
        counters: &mut SweepCounters,
    ) -> Result<(), ReactorError> {
        let mut fences = BTreeMap::new();
        let mut observed_at = BTreeMap::new();
        for execution in &report.executions {
            for entry in &execution.trace {
                let Some(identity) = entry.what.strip_prefix("intent:") else {
                    continue;
                };
                let Some(status) = self
                    .runtime
                    .intent_status(identity)
                    .await
                    .map_err(|error| ReactorError::Unavailable(error.to_string()))?
                else {
                    return Err(ReactorError::Unavailable(
                        "the renewal intent is missing".into(),
                    ));
                };
                if status.intent.kind != "decision_reevaluation" {
                    continue;
                }
                if status.state != "applied"
                    || status.receipt != Some(hodei_reactive::intent::Receipt::Applied)
                {
                    return Err(ReactorError::Unavailable(
                        "the renewal intent has no terminal receipt".into(),
                    ));
                }
                let subject = status
                    .intent
                    .payload
                    .get("subject")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        ReactorError::Unavailable("the renewal intent has no subject".into())
                    })?;
                let token = status.intent.payload.get("grant_fence").ok_or_else(|| {
                    ReactorError::Unavailable(
                        "the historical renewal intent has no snapshot fence".into(),
                    )
                })?;
                if token.get("version").and_then(serde_json::Value::as_u64) != Some(1) {
                    return Err(ReactorError::Unavailable(
                        "the renewal fence version is unsupported".into(),
                    ));
                }
                let fence: hodei_catalog::trust::GrantFence = serde_json::from_value(
                    token
                        .get("snapshot")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                )
                .map_err(|_| {
                    ReactorError::Unavailable(
                        "the historical renewal intent has no snapshot fence".into(),
                    )
                })?;
                let at: DateTime<Utc> = serde_json::from_value(
                    status
                        .intent
                        .payload
                        .get("at")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                )
                .map_err(|_| {
                    ReactorError::Unavailable("the renewal intent has no observation time".into())
                })?;
                fences.insert(subject.to_string(), fence);
                observed_at.insert(subject.to_string(), at);
            }
        }
        let mut newest: BTreeMap<String, hodei_trust_policy::promotion::PromotionDecision> =
            BTreeMap::new();
        for row in rows {
            let Some(subject) = row.subject.as_deref() else {
                continue;
            };
            if newest.contains_key(subject) {
                continue;
            }
            let decisions = self
                .decisions
                .list_for_subject(&row.account, subject)
                .await
                .map_err(|error| ReactorError::Unavailable(error.to_string()))?;
            let at = observed_at.get(subject).ok_or_else(|| {
                ReactorError::Unavailable(
                    "the renewal snapshot is not in the original intent".into(),
                )
            })?;
            let decision = decisions
                .into_iter()
                .find(|decision| {
                    decision.request.requested_at == *at && decision.request.subject == subject
                })
                .ok_or_else(|| {
                    ReactorError::Unavailable(
                        "the original renewal decision cannot be identified".into(),
                    )
                })?;
            newest.insert(subject.to_string(), decision);
        }
        let mut grants_by_subject: BTreeMap<String, Vec<hodei_catalog::TrustGrant>> =
            BTreeMap::new();
        for row in rows {
            let Some(subject) = row.subject.as_deref() else {
                continue;
            };
            let Some(decision) = newest.get(subject) else {
                continue;
            };
            if !decision.applied || decision.id.as_str() == row.decision_id {
                // Not a concession, or the very decision that already
                // granted it: nothing to renew, nothing to say twice.
                continue;
            }
            let Ok(digest) = digest_of_row(row) else {
                continue;
            };
            let grant = hodei_catalog::TrustGrant {
                account: row.account.clone(),
                repository: row.repository.clone(),
                digest,
                decision_id: decision.id.as_str().to_string(),
                actor: "reactor".to_string(),
                granted_at: now,
                revoked_at: None,
                revoked_by: None,
                revoke_reason: None,
                subject: Some(subject.to_string()),
                policy_version: Some(decision.trust.policy_version.clone()),
                capsule_hash: decision.trust.capsule_hash.clone(),
                risk_version: Some(decision.trust.risk_version),
                valid_until: Some(self.plane.validity_of(decision, now)),
            };
            grants_by_subject
                .entry(subject.into())
                .or_default()
                .push(grant);
        }
        for (subject, grants) in grants_by_subject {
            let fence = fences.get(&subject).ok_or_else(|| {
                ReactorError::Unavailable("the renewal snapshot has no admission fence".into())
            })?;
            self.ledger
                .grant_fenced(&grants, fence)
                .await
                .map_err(|error| ReactorError::Unavailable(error.to_string()))?;
            counters.regenerated += grants.len();
        }
        Ok(())
    }

    /// Reconciles a bounded page and acknowledges it only after every
    /// affected route has been applied successfully.
    pub async fn reconcile_impact_view(&self) -> Result<usize, ReactorError> {
        let (revision, position) = self
            .deltas
            .reconciliation_position()
            .await
            .map_err(ReactorError::Unavailable)?;
        let (deltas, next) = self
            .deltas
            .reconciliation_page(&position, MAX_RECONCILE_DELTAS)
            .await
            .map_err(ReactorError::Unavailable)?;

        if deltas.is_empty() && position.is_empty() {
            return Ok(0);
        }

        let mut done = 0;
        for delta in deltas {
            // `invalidated_by` says which routes the delta touches; the
            // apply is the view's own step, and a route that already
            // digested the graph's current truth says nothing here.
            let touched = self
                .view
                .invalidated_by(&delta)
                .await
                .map_err(|error| ReactorError::Unavailable(error.to_string()))?;
            if touched.is_empty() {
                continue;
            }
            self.view
                .apply_delta(&delta)
                .await
                .map_err(|error| ReactorError::Unavailable(error.to_string()))?;
            done += touched.len();
        }
        self.deltas
            .advance_reconciliation(revision, &next)
            .await
            .map_err(ReactorError::Unavailable)?;
        Ok(done)
    }

    /// The template of the graph tenant, for the wiring's diagnostics.
    pub fn the_limits(&self) -> &InvestigationConfig {
        &self.limits
    }
}

/// The account that owns an intent, derived from the HRN its payload names.
///
/// The `tenant` of an intent is the composition mark of the runtime (the
/// service is multi-account), so it cannot say whose intent it is. What
/// does: a decision reevaluation names its `subject` (an artifact HRN) and
/// a security case names its `advisory` (a vulnerability HRN of the graph
/// tenant). An intent that names neither has no owner, and an intent with
/// no owner belongs to nobody who may ask for it.
pub fn intent_owner_account(intent: &Intent) -> Option<String> {
    ["subject", "advisory"].iter().find_map(|field| {
        let text = intent.payload.get(*field)?.as_str()?;
        Hrn::from_string(text).map(|hrn| hrn.account_id().to_string())
    })
}

/// The digest a grant row names.
fn digest_of_row(row: &GrantSweepRow) -> Result<ContentDigest, String> {
    let algorithm = match row.digest_algorithm.as_str() {
        "sha256" => hodei_evidence::DigestAlgorithm::Sha256,
        "sha512" => hodei_evidence::DigestAlgorithm::Sha512,
        other => return Err(format!("the grant names an unknown algorithm {other}")),
    };
    let digest = ContentDigest {
        algorithm,
        value: row.digest.clone(),
    };
    if !digest.is_well_formed() {
        return Err("the grant names a digest that is not well formed".to_string());
    }
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hrn(text: &str) -> Hrn {
        Hrn::from_string(text).expect("a canonical HRN")
    }

    fn subject() -> Hrn {
        hrn(
            "hrn:hodei:artifacts:eu:acme:artifact/releases-sha256-0000000000000000000000000000000000000000000000000000000000000000",
        )
    }

    fn scope(event: &Event) -> ReadScope {
        ReadScope {
            tenant: COMPOSITION_MARK.to_string(),
            origin: hodei_reactive::intent::EventOrigin::new(event.id.clone(), Vec::new()),
            at: event.happened_at,
        }
    }

    // --- sanitize: the lossy name keeps identity, sheds the syntax. ---

    #[test]
    fn two_different_inputs_do_not_share_a_sanitized_name() {
        assert_ne!(
            sanitize("hrn:hodei:artifacts:eu:acme:Vulnerability/GHSA-a"),
            sanitize("hrn:hodei:artifacts:eu:acme:Vulnerability/GHSA-b"),
            "a collision here would say two advisories as one event"
        );
    }

    #[test]
    fn the_sanitized_name_keeps_only_what_an_id_can_carry() {
        let name = sanitize("hrn:hodei:artifacts:eu:acme:Vulnerability/GHSA-0001");
        assert!(!name.contains(':'));
        assert!(!name.contains('/'));
        assert!(name.contains("GHSA-0001"));
    }

    // --- digest_of_subject: the subject's tail is the concession's key. ---

    #[test]
    fn the_digest_is_read_back_from_the_subject_it_was_stamped_in() {
        let digest = ContentDigest::of_bytes(b"a body");
        let subject = crate::trust::hrn::artifact_hrn("eu", "acme", "releases", &digest);
        let read = digest_of_subject(&subject).expect("the subject names a digest");
        assert_eq!(read, format!("sha256:{}", digest.value));
    }

    #[test]
    fn a_subject_whose_tail_has_no_algorithm_dash_is_an_error_not_a_guess() {
        // The shape the cycle writes is `artifact/<repo>/<alg>-<hex>`; a
        // resource whose last segment carries no dash names no digest,
        // and reading one would be inventing the concession's key.
        let stranger = hrn("hrn:hodei:artifacts:eu:acme:artifact/releases");
        assert!(digest_of_subject(&stranger).is_err());
    }

    // --- the planners: the pass in the key is what lets time be said twice. ---

    #[tokio::test]
    async fn a_lapse_without_a_pass_is_skipped_and_a_lapse_says_one_intent_with_the_pass_in_its_key()
     {
        let event = Event::new(
            "evt-expiry-x",
            EventKind::ExceptionExpired,
            serde_json::json!({ "subject": subject().to_string() }),
            Utc::now(),
        );
        let planner = PlannedGrantExpiryReaction;
        assert!(
            matches!(planner.guard(&event), GuardOutcome::Skip(_)),
            "a lapse without a pass cannot be deduplicated by key"
        );

        let named = Event::new(
            "evt-expiry-y",
            EventKind::ExceptionExpired,
            serde_json::json!({ "subject": subject().to_string(), "pass": "2900000" }),
            Utc::now(),
        );
        assert!(matches!(planner.guard(&named), GuardOutcome::Pass));
        let plan = planner
            .plan(&named, &scope(&named))
            .await
            .expect("the plan is said");
        assert_eq!(plan.intents.len(), 1);
        assert!(
            plan.intents[0].idempotency_key.contains("2900000"),
            "the pass belongs in the key: without it the second lapse of a subject would be suppressed forever"
        );
    }

    #[tokio::test]
    async fn a_lapse_that_names_a_non_canonical_subject_is_refused_where_the_reason_can_be_named() {
        let event = Event::new(
            "evt-expiry-z",
            EventKind::ExceptionExpired,
            serde_json::json!({ "subject": "app-1.0.0", "pass": "1" }),
            Utc::now(),
        );
        let error = PlannedGrantExpiryReaction
            .plan(&event, &scope(&event))
            .await
            .expect_err("a stranger's subject is refused, not planned");
        assert!(
            !error.retryable,
            "a bad HRN is a bad input: retrying it would retry the same mistake"
        );
    }

    #[tokio::test]
    async fn the_drift_planner_says_one_intent_per_named_subject_and_refuses_a_stranger() {
        let one = subject();
        let event = Event::new(
            "evt-drift",
            EventKind::VulnerabilityAccepted,
            serde_json::json!({
                "policy_version": "2",
                "subjects": [one.to_string()],
            }),
            Utc::now(),
        );
        let planner = PlannedPolicyDriftReaction;
        assert!(matches!(planner.guard(&event), GuardOutcome::Pass));
        let plan = planner
            .plan(&event, &scope(&event))
            .await
            .expect("the drift is planned");
        assert_eq!(plan.intents.len(), 1);
        assert!(plan.intents[0].idempotency_key.contains(":drift:"));

        let polluted = Event::new(
            "evt-drift-bad",
            EventKind::VulnerabilityAccepted,
            serde_json::json!({
                "policy_version": "2",
                "subjects": ["not-an-hrn"],
            }),
            Utc::now(),
        );
        assert!(
            PlannedPolicyDriftReaction
                .plan(&polluted, &scope(&polluted))
                .await
                .is_err()
        );

        let empty = Event::new(
            "evt-drift-empty",
            EventKind::VulnerabilityAccepted,
            serde_json::json!({ "policy_version": "2", "subjects": [] }),
            Utc::now(),
        );
        assert!(
            matches!(
                PlannedPolicyDriftReaction.guard(&empty),
                GuardOutcome::Skip(_)
            ),
            "a drift that reaches nobody is not this behaviour's to answer"
        );
    }

    // --- the admission's own shape: what the cycle answers. ---

    #[test]
    fn a_displayed_reactor_error_names_the_truce_it_broke() {
        let text = ReactorError::BadRequest("the document is unreadable".to_string()).to_string();
        assert!(text.contains("unreadable"));
        let text = ReactorError::Unavailable("the graph did not answer".to_string()).to_string();
        assert!(text.contains("not answer") || text.contains("did not answer"));
    }
}

#[cfg(test)]
mod port_tests {
    //! The cycle's ports, tested without any engine: what the adapters of
    //! the engines must also honour.

    use std::sync::atomic::{AtomicUsize, Ordering};

    use hodei_risk::case::{BlastRadius, SubjectDepth};
    use hodei_risk_storage::RiskError;

    use super::*;

    #[tokio::test]
    async fn inventory_writer_persists_separate_reading_and_deduplicates() {
        use hodei_evidence::domain::evidence::{
            EvidenceRecord, EvidenceType, EvidenceVerification, Normalization,
        };
        use hodei_evidence::ports::EvidenceStore;
        use hodei_hub::BlobStore;
        let Ok(endpoint) = std::env::var("HODEI_GRAPH_IT_ENDPOINT") else {
            eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set");
            return;
        };
        let ca = std::env::var("HODEI_GRAPH_IT_CA").unwrap_or_default();
        let server_name = std::env::var("HODEI_GRAPH_IT_SERVER_NAME").unwrap_or_default();
        let user = std::env::var("HODEI_GRAPH_IT_USER").unwrap_or_default();
        let password = std::env::var("HODEI_GRAPH_IT_PASSWORD").unwrap_or_default();
        let mut config = format!(
            "endpoint = \"{endpoint}\"\n\n[tls]\nenabled = {}\nca_cert_path = \"{ca}\"\n",
            !ca.is_empty()
        );
        if !server_name.is_empty() {
            config.push_str(&format!("server_name = \"{server_name}\"\n"));
        }
        if !user.is_empty() {
            config.push_str(&format!(
                "\n[credentials]\nuserid = \"{user}\"\npassword = \"{password}\"\n"
            ));
        }
        let mut client = GraphClient::connect(
            hodei_graph_client::GraphClientConfig::from_toml_str(&config).unwrap(),
        )
        .await
        .unwrap();
        client.login().await.unwrap();
        let records = Arc::new(
            hodei_evidence_storage::DgraphEvidenceStore::open(Arc::new(client))
                .await
                .unwrap(),
        );
        let dir = tempfile::tempdir().unwrap();
        let blobs = Arc::new(hodei_hub::blob::FileBlobStore::new(dir.path()).unwrap());
        let writer = InventoryWriter {
            records: records.clone(),
            blobs: blobs.clone(),
        };
        let nonce = Utc::now().timestamp_nanos_opt().unwrap();
        let subject = Hrn::from_string(&format!(
            "hrn:hodei:artifacts:eu:acme:Artifact/hsp468-{nonce}"
        ))
        .unwrap();
        let document = r#"{"bomFormat":"CycloneDX","specVersion":"1.7","metadata":{"component":{"bom-ref":"root","name":"root"}},"compositions":[{"aggregate":"incomplete","assemblies":["root"]}]}"#;
        let digest = ContentDigest::of_bytes(document.as_bytes());
        let old =
            EvidenceRecord::builder(EvidenceId::new(format!("legacy-{nonce}")), subject.clone())
                .subjects(vec![subject.clone()])
                .evidence_type(EvidenceType::Sbom)
                .content(hodei_evidence::ContentRef::by_digest(digest.clone()))
                .verification(EvidenceVerification::verified("signature"))
                .normalization(Normalization::new("cyclonedx", "1.0.0"))
                .build();
        records.put(old.clone()).await.unwrap();
        let (first, second) = tokio::join!(
            writer.persist(&subject, &subject, document, Utc::now()),
            writer.persist(&subject, &subject, document, Utc::now())
        );
        first.unwrap();
        second.unwrap();
        assert_eq!(blobs.get(&digest).await.unwrap(), document.as_bytes());
        let found = records.evidence_of_subject("acme", &subject).await.unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(records.get(old.id()).await.unwrap(), Some(old));
        let new = found
            .iter()
            .find(|r| r.normalization().version == "2.0.0")
            .unwrap();
        assert_eq!(new.verification(), &EvidenceVerification::unverified());
        assert_eq!(
            new.inventory_scope().unwrap().compositions[0].aggregate,
            "incomplete"
        );
        let profile =
            CapsuleAssembler::new().assemble(&subject, std::slice::from_ref(new), Utc::now());
        assert_eq!(
            profile
                .profile
                .dimension(&hodei_evidence::domain::capsule::DimensionName::InventoryCompleteness)
                .unwrap()
                .state,
            hodei_evidence::domain::capsule::DimensionState::Partial
        );
    }

    const ADVISORY: &str = "hrn:hodei:artifacts:eu:acme:Vulnerability/GHSA-0001";

    /// A sink that remembers which tenant it was built for.
    struct TenantSink {
        tenant: String,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl SecurityCaseSink for TenantSink {
        async fn open_or_update(
            &self,
            _advisory: &str,
            _impacted: &[ImpactedSubject],
            _now: DateTime<Utc>,
        ) -> Result<String, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.tenant.clone())
        }
    }

    fn sink_over(opened: Arc<AtomicUsize>, calls: Arc<AtomicUsize>) -> PerTenantCaseSink {
        PerTenantCaseSink::new(InvestigationConfig::default(), move |tenant| {
            opened.fetch_add(1, Ordering::SeqCst);
            Arc::new(TenantSink {
                tenant: tenant.to_string(),
                calls: calls.clone(),
            })
        })
    }

    #[tokio::test]
    async fn the_case_goes_to_the_store_of_the_tenant_the_advisory_belongs_to() {
        let opened = Arc::new(AtomicUsize::new(0));
        let sink = sink_over(opened, Arc::new(AtomicUsize::new(0)));
        let acme = sink
            .open_or_update(ADVISORY, &[], Utc::now())
            .await
            .expect("the case is opened");
        let other = sink
            .open_or_update(
                "hrn:hodei:artifacts:eu:other:Vulnerability/GHSA-0001",
                &[],
                Utc::now(),
            )
            .await
            .expect("the case is opened");
        assert!(acme.contains(":acme:"), "the tenant of acme: {acme}");
        assert!(other.contains(":other:"), "the tenant of other: {other}");
        assert_ne!(acme, other, "one account never shares the store of another");
    }

    #[tokio::test]
    async fn a_tenant_store_is_built_once_and_reused() {
        let opened = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let sink = sink_over(opened.clone(), calls.clone());
        for _ in 0..3 {
            sink.open_or_update(ADVISORY, &[], Utc::now())
                .await
                .expect("the case is opened");
        }
        assert_eq!(opened.load(Ordering::SeqCst), 1, "built once per tenant");
        assert_eq!(calls.load(Ordering::SeqCst), 3, "and used every time");
    }

    #[tokio::test]
    async fn an_advisory_that_is_not_an_hrn_opens_no_store() {
        let opened = Arc::new(AtomicUsize::new(0));
        let sink = sink_over(opened.clone(), Arc::new(AtomicUsize::new(0)));
        assert!(
            sink.open_or_update("GHSA-0001", &[], Utc::now())
                .await
                .is_err()
        );
        assert_eq!(opened.load(Ordering::SeqCst), 0);
    }

    /// A radius reader that counts its questions and answers a fixed radius.
    struct FixedRadius {
        asked: Arc<AtomicUsize>,
        radius: BlastRadius,
    }

    #[async_trait::async_trait]
    impl BlastRadiusReader for FixedRadius {
        async fn blast_radius_of(
            &self,
            _tenant: &Hrn,
            _vulnerability: &Hrn,
        ) -> Result<BlastRadius, RiskError> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            Ok(self.radius.clone())
        }
    }

    fn depth(subject: &str, depth: usize) -> SubjectDepth {
        SubjectDepth {
            subject: subject.to_string(),
            depth,
            deployments: vec![format!("{subject}/deployment")],
        }
    }

    #[tokio::test]
    async fn the_radius_keeps_only_the_subjects_below_the_component() {
        let asked = Arc::new(AtomicUsize::new(0));
        let radius = GraphBlastRadius::new(
            Arc::new(FixedRadius {
                asked: asked.clone(),
                radius: BlastRadius {
                    affected_subjects: Vec::new(),
                    affected_deployments: Vec::new(),
                    affected_components: Vec::new(),
                    depths: vec![depth("component", 0), depth("artifact", 1)],
                },
            }),
            InvestigationConfig::default(),
        );
        let impacted = radius
            .impacted("acme", ADVISORY)
            .await
            .expect("the radius is answered");
        assert_eq!(impacted.len(), 1, "depth zero is a fact, not a subject");
        assert_eq!(impacted[0].subject, "artifact");
        assert_eq!(
            impacted[0].deployment.as_deref(),
            Some("artifact/deployment")
        );
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_identity_gate_closes_before_the_port_is_asked() {
        let asked = Arc::new(AtomicUsize::new(0));
        let radius = GraphBlastRadius::new(
            Arc::new(FixedRadius {
                asked: asked.clone(),
                radius: BlastRadius {
                    affected_subjects: Vec::new(),
                    affected_deployments: Vec::new(),
                    affected_components: Vec::new(),
                    depths: Vec::new(),
                },
            }),
            InvestigationConfig::default(),
        );
        assert!(radius.impacted("", ADVISORY).await.is_err());
        assert!(radius.impacted("other", ADVISORY).await.is_err());
        assert!(radius.impacted("acme", "not-an-hrn").await.is_err());
        assert_eq!(asked.load(Ordering::SeqCst), 0, "no question was asked");
    }
}
