//! The risk facts the promotion decision measures against.
//!
//! The graph of impact (the materialized view of advisories reaching
//! subjects) is the only authority for these facts; this module holds the
//! fallback used when a deployment has no graph, and the translation from
//! the graph's answer to the contract of the trust policy.
//!
//! Beside the legacy translation, this module assembles the SEPARATED
//! contextual report -- what the dependency graph says reaches the
//! subject, what code analyses observed, and what the in-force
//! statements say about exposure -- from what the platform actually
//! holds: the acceptances of the statements, the evidence of the
//! analyses, and the dated exploitation signals the operator wired
//! behind a table. Nothing here invents a measurement: what nobody
//! measured says unknown, what was partly measured says partial.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use hodei_risk::vex::{VexAcceptance, VexStatus};
use hodei_risk_storage::subject_risk::{
    AdvisorySeverity, FactsCoverage, MemoryCatalog, RiskFactsError, RiskFactsReader, SubjectFacts,
};
use hodei_trust_policy::context::{Exposure, RiskFacts};
use hodei_trust_policy::risk_context::{
    CodeReachabilityDimension, ContextualRisk, DatedSignal, DependencyDimension, DimensionState,
    ExposureDimension, LapsedStatement, ObservedExposure, ObservedReachability, RiskCoverage,
    RiskSource, StatementInForce,
};
use kernel::Hrn;

/// The minimum severity catalog an operator can give the deployment: a
/// JSON object mapping advisory HRN to `"critical"` or `"other"`.
///
/// A name the catalog does not carry is not smoothed into `"other"`: it
/// keeps the answer incomplete, and an incomplete answer establishes no
/// risk.
pub fn load_risk_catalog(path: &str) -> Result<MemoryCatalog, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("the risk catalog of {path} could not be read: {error}"))?;
    let entries: BTreeMap<String, String> = serde_json::from_str(&text)
        .map_err(|error| format!("the risk catalog of {path} is not a JSON object: {error}"))?;
    let severities: Vec<(String, AdvisorySeverity)> = entries
        .into_iter()
        .filter_map(|(advisory, name)| {
            let severity = match name.to_ascii_lowercase().as_str() {
                "critical" => AdvisorySeverity::Critical,
                "other" => AdvisorySeverity::Other,
                other => {
                    tracing::warn!(
                        advisory = %advisory,
                        severity = other,
                        "the risk catalog names a severity nobody knows: the advisory stays unknown"
                    );
                    return None;
                }
            };
            Some((advisory, severity))
        })
        .collect();
    Ok(MemoryCatalog::new(severities))
}

/// The reader of a deployment without risk graph: it answers, and what it
/// says is that nothing was measured.
///
/// It is not a refusal and not a zero: the facts it produces are
/// `established: false` with version zero, and a policy that requires the
/// risk does not grant on them.
pub struct UnmeasuredRiskFacts;

#[async_trait::async_trait]
impl RiskFactsReader for UnmeasuredRiskFacts {
    async fn risk_facts(
        &self,
        _tenant: &Hrn,
        _subject: &Hrn,
    ) -> Result<SubjectFacts, RiskFactsError> {
        Ok(SubjectFacts::unknown())
    }
}

/// The graph's answer, in the words the trust policy understands.
///
/// The exposure and the VEX are not persisted by the graph yet, and the
/// translation says so instead of inventing them: an exposure nobody
/// measured is `Unknown`, and no VEX statement was accepted without being
/// recorded.
pub fn to_trust_facts(facts: &SubjectFacts) -> RiskFacts {
    RiskFacts {
        critical_known: facts.critical_known,
        critical_reachable: facts.critical_reachable,
        exposure: Exposure::Unknown,
        vex_accepted: 0,
        established: facts.established,
        risk_version: facts.version,
        contextual: None,
    }
}

/// The translation, with the separated contextual block attached.
///
/// The legacy fields are the ones [`to_trust_facts`] says: the
/// separation ADDS the naming, it does not rewrite the counts, and a
/// policy that reads the legacy fields decides exactly as before.
pub fn to_trust_facts_with_context(facts: &SubjectFacts, contextual: ContextualRisk) -> RiskFacts {
    let mut translated = to_trust_facts(facts);
    translated.contextual = Some(contextual);
    translated
}

/// The dated exploitation signals a deployment may wire: KEV and EPSS
/// arrive behind this port, as feeds, never as a scanner and never as a
/// live validation of exploitation.
///
/// An empty answer is an empty feed, not an absence of exploitation:
/// what the feed does not carry is not known, and nothing here turns
/// an unknown dimension into a measured one.
pub trait ExploitationSignals: Send + Sync {
    /// The signals the feeds currently carry, each with the moment it
    /// was observed.
    fn signals(&self) -> Vec<DatedSignal>;
}

/// A signal table held in memory: what the operator pasted from a feed
/// into the deployment, each entry with the moment it was observed.
///
/// It is a table and nothing else: no network, no refresh, no scanner.
/// An entry that was never pasted is a signal the deployment does not
/// have, and the report says so by carrying no signal.
#[derive(Debug, Default, Clone)]
pub struct SignalTable {
    entries: Vec<DatedSignal>,
}

impl SignalTable {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one signal, with the moment the feed said it.
    pub fn record(&mut self, signal: DatedSignal) {
        self.entries.push(signal);
    }
}

impl ExploitationSignals for SignalTable {
    fn signals(&self) -> Vec<DatedSignal> {
        let mut entries = self.entries.clone();
        entries.sort_by(|left, right| {
            (&left.source, &left.advisory).cmp(&(&right.source, &right.advisory))
        });
        entries
    }
}

/// The inputs the contextual report is built from, beyond the counts:
/// the accepted VEX statements the platform holds, the reachability
/// evidence it holds, and the signal table the operator wired.
pub struct ContextualInputs<'a> {
    /// The acceptances that were granted, whatever their force is now:
    /// the report separates what is in force from what lapsed.
    pub vex_acceptances: &'a [VexAcceptance],
    /// The code analyses the platform holds for the subject's source.
    pub reachability_evidence: &'a [hodei_reachability::ReachabilityEvidence],
    /// The dated exploitation signals the deployment wired, if any.
    pub signals: &'a dyn ExploitationSignals,
}

/// Builds the separated contextual report from what the platform
/// actually holds.
///
/// The rules the builder keeps, and they are the honesty rules:
///
/// * A dimension the platform holds nothing for says UNKNOWN, and its
///   counts stay `None`. An absence of measurement is never converted
///   into a zero, and never into an invented refusal.
/// * A dimension whose reading did not cover the whole question says
///   PARTIAL and names what was left out, whatever its counts are. A
///   fresher source does not turn a partial answer into a whole one:
///   the signals of the feeds are facts of the feeds, and they never
///   lift a coverage.
/// * The exposure dimension reads ONLY the acceptances that are in
///   force at `now`. A withdrawn acceptance and an expired one are
///   listed among the lapsed, with the moment and the reason, and what
///   they declared stops counting.
pub fn contextual_report(
    facts: &SubjectFacts,
    inputs: &ContextualInputs<'_>,
    now: DateTime<Utc>,
) -> ContextualRisk {
    let dependency = dependency_dimension(facts);
    let code_reachability = code_reachability_dimension(inputs.reachability_evidence);
    let (exposure, signals) = exposure_dimension(inputs, now);
    ContextualRisk {
        version: hodei_trust_policy::risk_context::RISK_CONTEXT_VERSION.to_string(),
        dependency,
        code_reachability,
        exposure,
        signals,
        reasons: Vec::new(),
    }
    .explained()
}

/// The dependency dimension, from what the impact view answered.
///
/// A reading whose coverage is complete says MEASURED, with the counts
/// it verified. A reading that was never made says UNKNOWN, and the
/// counts stay `None`: nobody measured, so there is no count to show.
/// A reading that answered something but not whole says PARTIAL, with
/// the counts it had and the reason they are not the whole answer.
fn dependency_dimension(facts: &SubjectFacts) -> DependencyDimension {
    let state = match facts.coverage {
        FactsCoverage::Complete => DimensionState::Measured,
        FactsCoverage::StaleView | FactsCoverage::SeverityUnknown => DimensionState::Partial,
        FactsCoverage::Unmeasured => DimensionState::Unknown,
    };
    let measured = state != DimensionState::Unknown;
    let coverage = match (facts.coverage, state) {
        (FactsCoverage::Complete, _) => RiskCoverage::Complete,
        (FactsCoverage::StaleView, _) => RiskCoverage::Partial {
            missing: vec![
                "the materialized view is behind the ledger, and what it has not rebuilt yet is not counted".to_string(),
            ],
        },
        (FactsCoverage::SeverityUnknown, _) => RiskCoverage::Partial {
            missing: vec![
                "some advisory that reaches the subject has no known severity, or a row could not be read".to_string(),
            ],
        },
        (FactsCoverage::Unmeasured, _) => RiskCoverage::Unmeasured,
    };
    DependencyDimension {
        state,
        // The counts only exist when the view measured something: the
        // absence of a measurement is not a zero.
        criticals: measured.then_some(facts.critical_reachable),
        reaching: measured.then_some(facts.advisories_reaching),
        advisories: facts.advisories_named.clone(),
        ledger_version: (facts.version > 0).then_some(facts.version),
        sources: measured
            .then_some(RiskSource {
                name: "impact_view".to_string(),
                method: "dependency_walk".to_string(),
                advisory_data_version: None,
                feed_version: (facts.version > 0).then_some(facts.version),
                observed_at: Utc::now(),
            })
            .into_iter()
            .collect(),
        coverage,
    }
}

/// The code reachability dimension, from the analyses the platform
/// holds.
///
/// No evidence says UNKNOWN: no analyser observed the subject, and
/// neither direction is claimed. An evidence whose coverage is partial
/// or that carries limitations says PARTIAL: what the analysis could
/// not resolve is unknown, never unreachable, and a partial analysis
/// is never presented as a whole one.
fn code_reachability_dimension(
    evidence: &[hodei_reachability::ReachabilityEvidence],
) -> CodeReachabilityDimension {
    if evidence.is_empty() {
        return CodeReachabilityDimension {
            state: DimensionState::Unknown,
            observed: Vec::new(),
            sources: Vec::new(),
            coverage: RiskCoverage::Unmeasured,
        };
    }
    let mut observed = Vec::new();
    let mut complete = true;
    let mut missing: Vec<String> = Vec::new();
    for item in evidence {
        observed.push(ObservedReachability {
            analyzer: item.analyzer.name.clone(),
            analyzer_version: item.analyzer.version.clone(),
            source_revision: item.coverage.source_revision.clone(),
            entry_points: item.entry_points.len() as u32,
            call_edges: item.call_edges.len() as u32,
            limitations: item
                .limitations
                .iter()
                .map(|limitation| limitation.as_str().to_string())
                .collect(),
            complete_coverage: item.coverage.complete,
        });
        if !item.coverage.complete {
            complete = false;
            missing.push(format!(
                "the analysis of {} did not cover all the code",
                item.analyzer.name,
            ));
        }
        if !item.limitations.is_empty() {
            complete = false;
            missing.push(format!(
                "the analysis of {} could not resolve {} thing(s)",
                item.analyzer.name,
                item.limitations.len(),
            ));
        }
    }
    CodeReachabilityDimension {
        state: if complete {
            DimensionState::Measured
        } else {
            DimensionState::Partial
        },
        observed,
        sources: evidence
            .iter()
            .map(|item| RiskSource {
                name: "call_graph_analysis".to_string(),
                method: "call_graph_analysis".to_string(),
                advisory_data_version: None,
                feed_version: None,
                observed_at: item.analyzed_at,
            })
            .collect(),
        coverage: if complete {
            RiskCoverage::Complete
        } else {
            RiskCoverage::Partial { missing }
        },
    }
}

/// The exposure dimension, from the acceptances, and the dated signals
/// beside them.
///
/// Only the acceptances that are in force at `now` speak: a withdrawn
/// acceptance and an expired one move to the lapsed, with the moment
/// and the reason, and what they declared does not count. Nothing in
/// force says UNKNOWN: not known is not "not exposed".
fn exposure_dimension(
    inputs: &ContextualInputs<'_>,
    now: DateTime<Utc>,
) -> (ExposureDimension, Vec<DatedSignal>) {
    let mut statements_in_force = Vec::new();
    let mut statements_lapsed = Vec::new();
    let mut not_exposed: Vec<String> = Vec::new();
    let mut exposed: Vec<String> = Vec::new();
    for acceptance in inputs.vex_acceptances {
        if let Some(why) = acceptance.lapsed_because(now) {
            statements_lapsed.push(LapsedStatement {
                id: acceptance.statement.id.clone(),
                emitter: acceptance.statement.author.clone().unwrap_or_default(),
                vulnerability: acceptance.statement.vulnerability.clone(),
                why,
            });
            continue;
        }
        let reference = StatementInForce {
            id: acceptance.statement.id.clone(),
            emitter: acceptance.statement.author.clone().unwrap_or_default(),
            vulnerability: acceptance.statement.vulnerability.clone(),
            product: acceptance.statement.products.join(", "),
            product_version: acceptance.product_version.clone(),
            advisory_data_version: acceptance.advisory_data_version.clone(),
            status: acceptance.statement.status.as_str().to_string(),
            accepted_at: acceptance.validity.accepted_at,
            valid_until: acceptance.validity.valid_until,
        };
        match acceptance.statement.status {
            VexStatus::NotAffected | VexStatus::Fixed => {
                not_exposed.push(acceptance.statement.id.clone());
            }
            VexStatus::Affected => exposed.push(acceptance.statement.id.clone()),
            // Under investigation says nothing about the exposure: it
            // is listed, and it decides nothing.
            VexStatus::UnderInvestigation => {}
        }
        statements_in_force.push(reference);
    }

    let observed = if !exposed.is_empty() {
        Some(ObservedExposure::Exposed {
            statements: exposed,
        })
    } else if !not_exposed.is_empty() {
        Some(ObservedExposure::NotExposed {
            statements: not_exposed,
        })
    } else {
        None
    };
    let state = if statements_in_force.is_empty() {
        DimensionState::Unknown
    } else {
        DimensionState::Measured
    };
    let coverage = if statements_in_force.is_empty() {
        RiskCoverage::Unmeasured
    } else {
        RiskCoverage::Complete
    };
    let sources = statements_in_force
        .iter()
        .map(|statement| RiskSource {
            name: "vex_statement".to_string(),
            method: "statement_in_force".to_string(),
            advisory_data_version: Some(statement.advisory_data_version.clone()),
            feed_version: None,
            observed_at: statement.accepted_at,
        })
        .collect();
    let signals = inputs.signals.signals();
    (
        ExposureDimension {
            state,
            observed,
            statements_in_force,
            statements_lapsed,
            sources,
            coverage,
        },
        signals,
    )
}

/// The risk facts of the promotion on the graph profile (HSP-314 F3a): the
/// reader is [`DgraphRiskFacts`] over the impact view of the SAME alpha, with
/// the severity catalog the operator gave the deployment
/// (`trust.risk_catalog_file`, the same rule as the embedded profile: an
/// unreadable catalog leaves the facts UNKNOWN, it does not stop the boot).
///
/// The impact view this reader consults is maintained by the reactor wired
/// in [`crate::reactor_dgraph`] (HSP-314 F3b-3): until an advisory has been
/// accepted the tenant has no materialized routes, the view is never
/// "current", and the facts stay `established: false` ("not measured"),
/// always fail-closed.
pub async fn wire_graph_risk_facts(
    state: crate::app_state::AppState,
    config: &crate::config::AppConfig,
    graph: &crate::profile::GraphAuthority,
) -> Result<crate::app_state::AppState, Box<dyn std::error::Error + Send + Sync>> {
    use hodei_risk_storage::dgraph_view::DgraphImpactView;
    use hodei_risk_storage::subject_risk::{AdvisoryCatalog, DgraphRiskFacts, EmptyCatalog};
    use std::sync::Arc;
    let catalog: Arc<dyn AdvisoryCatalog> = match config.trust.risk_catalog_file.as_deref() {
        Some(path) => match crate::risk_facts::load_risk_catalog(path) {
            Ok(catalog) => Arc::new(catalog),
            Err(error) => {
                tracing::warn!("{error}: the risk facts will stay UNKNOWN");
                Arc::new(EmptyCatalog)
            }
        },
        None => Arc::new(EmptyCatalog),
    };
    let store = Arc::new(hodei_evidence_storage::DgraphGraphStore::new(
        graph.client.clone(),
    ));
    let frontier = Arc::new(
        hodei_evidence_storage::DgraphProjectionFrontier::open(
            graph.client.clone(),
            graph.tenant.as_str(),
        )
        .await
        .map_err(|error| {
            format!("the projection frontier of the risk view could not open: {error}")
        })?,
    );
    let view = Arc::new(DgraphImpactView::new(graph.client.clone(), store, frontier));
    Ok(state.with_risk_facts(Arc::new(DgraphRiskFacts::new(view, catalog))))
}
