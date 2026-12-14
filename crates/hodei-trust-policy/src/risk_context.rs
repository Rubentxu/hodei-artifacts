//! The separated contextual facts of one subject, next to the legacy
//! risk contract.
//!
//! The legacy [`crate::context::RiskFacts`] carries one number the
//! policies were written against, and that number is derived from the
//! paths of a dependency graph. It cannot say which of the three things
//! a reader actually wants told apart it is talking about: what the
//! dependency graph says reaches the subject, what a code analysis
//! observed, and what the exposure evidence says. This module names the
//! three, and each of them travels with its own state, its own sources
//! and its own declared coverage.
//!
//! The contract that makes the separation honest:
//!
//! * A dimension nobody measured says **unknown**, and unknown is not
//!   zero. A `criticals: None` is not a count of zero criticals; it is
//!   the absence of a measurement.
//! * A dimension measured only in part says **partial**, and the
//!   partial answer names what it did not cover. A fresher source does
//!   not turn a partial answer into a whole one.
//! * Every dimension says WHERE its answer came from: the name of the
//!   source, the method the answer was derived with, the version of the
//!   advisory data it read and the moment it was observed.
//! * The report carries the facts and the reasons of the result, in an
//!   attention order whose criteria the report itself states first.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The version of the contextual facts contract.
///
/// The legacy fields of [`crate::context::RiskFacts`] keep the contract
/// the policies are written against; the separated dimensions travel in
/// their own block, named by this version, so a reader can tell a
/// report of this contract from one of another shape.
pub const RISK_CONTEXT_VERSION: &str = "2.0.0";

/// Which of the three contextual dimensions a fact or a reason speaks
/// about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskDimension {
    /// What the dependency graph says reaches the subject. It is the
    /// dimension the legacy count is derived from: paths of relation
    /// edges, never code reachability.
    Dependency,
    /// What a code analysis observed about the code of the subject.
    CodeReachability,
    /// What the accepted, in-force statements say about the subject
    /// being exposed.
    Exposure,
}

impl RiskDimension {
    /// The name of the dimension.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Dependency => "dependency",
            Self::CodeReachability => "code_reachability",
            Self::Exposure => "exposure",
        }
    }
}

/// The state of one dimension's measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DimensionState {
    /// Measured, and the measurement covered the whole question.
    Measured,
    /// Measured only in part; the rest was not covered, and the
    /// coverage says what was left out.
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskCoverage {
    /// The measurement covered everything the question is about.
    Complete,
    /// The measurement covered some of it; every thing it did not
    /// cover is named.
    Partial {
        /// What was left out, in the words the source gave.
        missing: Vec<String>,
    },
    /// Nothing was measured.
    Unmeasured,
}

/// Where one dimension's answer came from.
///
/// A source names itself, the method the answer was derived with, the
/// version of the advisory data it read and the moment it was observed.
/// A source that cannot name its data cannot be judged, and the
/// dimension it feeds is honest about that by carrying the absence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskSource {
    /// The name of the source: `impact_view`, `vex_statement`,
    /// `call_graph_analysis`, `kev`, `epss`.
    pub name: String,
    /// How the answer was derived: `dependency_walk`,
    /// `statement_in_force`, `call_graph_analysis`, `catalogue_entry`.
    pub method: String,
    /// The version of the advisory data the source read, when the
    /// source names one.
    pub advisory_data_version: Option<String>,
    /// The version of the feed or ledger the answer is complete up to,
    /// when the source has one.
    pub feed_version: Option<u64>,
    /// The moment the source was observed.
    pub observed_at: DateTime<Utc>,
}

/// The dependency dimension: what the impact view says reaches the
/// subject through dependency paths.
///
/// The paths of the impact view are relation edges -- advisory to
/// component, component to artifact, artifact to dependent. They are
/// NOT code reachability, and this dimension never claims to be: a
/// critical advisory here is a critical advisory a dependency path
/// connects, whether or not the product ever calls the vulnerable code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyDimension {
    /// The state of the measurement.
    pub state: DimensionState,
    /// The critical advisories the dependency paths bring, when the
    /// view measured them. `None` is the absence of a measurement,
    /// never a verified zero.
    pub criticals: Option<u32>,
    /// The advisories that reach the subject at all, when measured.
    pub reaching: Option<u32>,
    /// The advisories that reach the subject, named. Advisories whose
    /// severity nobody knows are named here too: they reach, and that
    /// is exactly why an answer can be incomplete.
    pub advisories: Vec<String>,
    /// The version of the ledger the answer is complete up to, when
    /// the ledger said one.
    pub ledger_version: Option<u64>,
    /// Where the answer came from.
    pub sources: Vec<RiskSource>,
    /// What the measurement covered.
    pub coverage: RiskCoverage,
}

/// One observation of a code analysis, as the evidence carried it.
///
/// The counts are the counts the evidence itself carries: the entry
/// points and the call edges it recorded. Nothing here is derived on
/// the subject's behalf -- an observation that says nothing about the
/// subject's symbols says nothing, and this block does not invent it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedReachability {
    /// The name of the analyser that produced the evidence.
    pub analyzer: String,
    /// The version of the analyser: the same source analysed by two
    /// versions can give two answers.
    pub analyzer_version: String,
    /// The revision of the source the analysis covered.
    pub source_revision: String,
    /// The entry points the analysis started from.
    pub entry_points: u32,
    /// The call edges the analysis recorded.
    pub call_edges: u32,
    /// What the analysis could not resolve. Every one of these is a
    /// reason the answer is unknown where it is, never unreachable.
    pub limitations: Vec<String>,
    /// Whether the analysis covered all the code of the application.
    pub complete_coverage: bool,
}

/// The code reachability dimension: what code analyses observed.
///
/// The platform wires no analyser today; the honest answer of a
/// deployment without evidence is unknown, and an evidence whose
/// coverage is partial or that carries limitations yields a partial
/// answer, never a proof of absence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeReachabilityDimension {
    /// The state of the measurement.
    pub state: DimensionState,
    /// The observations the platform holds, when it holds any.
    pub observed: Vec<ObservedReachability>,
    /// Where the answer came from.
    pub sources: Vec<RiskSource>,
    /// What the measurement covered.
    pub coverage: RiskCoverage,
}

/// One accepted statement that is in force, as the acceptance carries
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatementInForce {
    /// The identifier of the statement.
    pub id: String,
    /// Who made the statement: the emitter the platform accepted.
    pub emitter: String,
    /// The vulnerability the statement is about.
    pub vulnerability: String,
    /// The product the statement covers.
    pub product: String,
    /// The version of the product the statement was accepted for.
    pub product_version: String,
    /// The version of the advisory data the statement was checked
    /// against.
    pub advisory_data_version: String,
    /// What the statement declares, as its status names it.
    pub status: String,
    /// When the platform accepted it.
    pub accepted_at: DateTime<Utc>,
    /// Until when the acceptance is in force.
    pub valid_until: DateTime<Utc>,
}

/// One accepted statement whose force ended, and why.
///
/// A lapsed statement is listed, not counted: what it declared does
/// not speak for the subject anymore, and the report says so instead
/// of quietly keeping the old answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LapsedStatement {
    /// The identifier of the statement.
    pub id: String,
    /// Who made the statement.
    pub emitter: String,
    /// The vulnerability the statement was about.
    pub vulnerability: String,
    /// Why its force ended: withdrawn at a moment, or its validity
    /// ended at a moment.
    pub why: String,
}

/// What the in-force statements say about the subject being exposed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservedExposure {
    /// Statements in force declare the subject is not exposed through
    /// the vulnerabilities they cover.
    NotExposed { statements: Vec<String> },
    /// Statements in force declare the subject IS exposed.
    Exposed { statements: Vec<String> },
}

/// The exposure dimension: what the accepted, in-force statements say.
///
/// Nothing in force says unknown, and unknown is never dressed as
/// "not exposed". A statement whose withdrawal was recorded or whose
/// validity ended stops counting the moment it lapsed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExposureDimension {
    /// The state of the measurement.
    pub state: DimensionState,
    /// What the in-force statements say, when any is in force.
    pub observed: Option<ObservedExposure>,
    /// The statements that are in force.
    pub statements_in_force: Vec<StatementInForce>,
    /// The statements whose force ended. They are listed, not counted.
    pub statements_lapsed: Vec<LapsedStatement>,
    /// Where the answer came from.
    pub sources: Vec<RiskSource>,
    /// What the measurement covered.
    pub coverage: RiskCoverage,
}

/// One dated exploitation signal, as a feed carries it.
///
/// A signal is a FACT about what a feed said at a moment. It is never
/// a measurement of the subject's exposure and never turns an unknown
/// dimension into a measured one; it is listed so a reader can weigh
/// it, with the moment it was observed attached.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DatedSignal {
    /// The feed the signal comes from: `kev`, `epss`.
    pub source: String,
    /// The advisory the feed said it about.
    pub advisory: String,
    /// The moment the feed said it.
    pub observed_at: DateTime<Utc>,
    /// What the feed said, in the feed's own words.
    pub detail: String,
}

/// One reason of the result: the dimension it is about and the words
/// that say what happened there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskReason {
    /// The dimension the reason is about.
    pub dimension: RiskDimension,
    /// The words of the reason.
    pub detail: String,
}

/// The separated contextual facts of one subject.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextualRisk {
    /// The version of this contract.
    pub version: String,
    /// What the dependency graph says reaches the subject.
    pub dependency: DependencyDimension,
    /// What code analyses observed.
    pub code_reachability: CodeReachabilityDimension,
    /// What the in-force statements say about exposure.
    pub exposure: ExposureDimension,
    /// The dated exploitation signals the adapter had, if any. They
    /// are facts of the feeds, not measurements of the subject.
    pub signals: Vec<DatedSignal>,
    /// The facts and the motives of the result, in the attention order
    /// the first reason states.
    pub reasons: Vec<RiskReason>,
}

impl ContextualRisk {
    /// A report whose dimensions nobody measured: every dimension says
    /// unknown, and the reasons say why nothing was measured.
    pub fn unmeasured() -> Self {
        Self {
            version: RISK_CONTEXT_VERSION.to_string(),
            dependency: DependencyDimension {
                state: DimensionState::Unknown,
                criticals: None,
                reaching: None,
                advisories: Vec::new(),
                ledger_version: None,
                sources: Vec::new(),
                coverage: RiskCoverage::Unmeasured,
            },
            code_reachability: CodeReachabilityDimension {
                state: DimensionState::Unknown,
                observed: Vec::new(),
                sources: Vec::new(),
                coverage: RiskCoverage::Unmeasured,
            },
            exposure: ExposureDimension {
                state: DimensionState::Unknown,
                observed: None,
                statements_in_force: Vec::new(),
                statements_lapsed: Vec::new(),
                sources: Vec::new(),
                coverage: RiskCoverage::Unmeasured,
            },
            signals: Vec::new(),
            reasons: Vec::new(),
        }
        .explained()
    }

    /// Fills the reasons of the report, in the attention order, with
    /// the criteria of the order stated first.
    ///
    /// The order attends, first, whatever CONTRADICTS safety (an
    /// observed exposure that says the subject IS exposed, measured
    /// criticals through dependency paths); then what is only partly
    /// covered, because a partial answer read as a whole one is the
    /// mistake this contract exists to prevent; then the dated signals,
    /// newest first, because they are facts of the feeds and not of the
    /// subject; and last, what is simply not known.
    pub fn explained(mut self) -> Self {
        let mut reasons: Vec<RiskReason> = Vec::new();
        reasons.push(RiskReason {
            dimension: RiskDimension::Dependency,
            detail: ATTENTION_CRITERIA.to_string(),
        });

        // What contradicts safety first.
        if let Some(ObservedExposure::Exposed { statements }) = &self.exposure.observed {
            reasons.push(RiskReason {
                dimension: RiskDimension::Exposure,
                detail: format!(
                    "statements in force declare the subject exposed: {}",
                    statements.join(", ")
                ),
            });
        }
        if self.dependency.state == DimensionState::Measured {
            let criticals = self.dependency.criticals.unwrap_or_default();
            let reaching = self.dependency.reaching.unwrap_or_default();
            reasons.push(RiskReason {
                dimension: RiskDimension::Dependency,
                detail: format!(
                    "the dependency view measured {criticals} critical advisories of {reaching} reaching the subject through dependency paths, complete up to ledger version {}",
                    self.dependency.ledger_version.unwrap_or_default(),
                ),
            });
        }

        // What is only partly covered, before what is unknown: a
        // partial answer read as a whole one is the mistake to prevent.
        for (dimension, detail) in self.partial_details() {
            reasons.push(RiskReason { dimension, detail });
        }

        // The dated signals, newest first.
        let mut signals = self.signals.clone();
        signals.sort_by(|left, right| right.observed_at.cmp(&left.observed_at));
        for signal in &signals {
            reasons.push(RiskReason {
                dimension: RiskDimension::Exposure,
                detail: format!(
                    "the {} feed said, at {}, about {}: {}",
                    signal.source,
                    signal.observed_at.to_rfc3339(),
                    signal.advisory,
                    signal.detail,
                ),
            });
        }

        // What is not known, said as such.
        for (dimension, detail) in self.unknown_details() {
            reasons.push(RiskReason { dimension, detail });
        }

        self.reasons = reasons;
        self
    }

    /// The reasons of the dimensions that are only partly covered.
    fn partial_details(&self) -> Vec<(RiskDimension, String)> {
        let mut details = Vec::new();
        match (&self.dependency.state, &self.dependency.coverage) {
            (DimensionState::Partial, RiskCoverage::Partial { missing }) => {
                details.push((
                    RiskDimension::Dependency,
                    format!(
                        "the dependency answer covers only part of the question ({}): the counts it carries are not the whole answer",
                        missing.join("; "),
                    ),
                ));
            }
            _ => {}
        }
        if self.code_reachability.state == DimensionState::Partial {
            details.push((
                RiskDimension::CodeReachability,
                "the code reachability answer covers only part of the code: what the analyses could not resolve is unknown, never unreachable".to_string(),
            ));
        }
        if self.exposure.state == DimensionState::Partial {
            details.push((
                RiskDimension::Exposure,
                "the exposure answer covers only part of the question: a fresh source does not turn a partial coverage into a whole one".to_string(),
            ));
        }
        details
    }

    /// The reasons of the dimensions that nobody measured.
    fn unknown_details(&self) -> Vec<(RiskDimension, String)> {
        let mut details = Vec::new();
        if self.dependency.state.is_unknown() {
            details.push((
                RiskDimension::Dependency,
                "the dependency dimension was not measured: there is no count, and the absence of a measurement is not a zero".to_string(),
            ));
        }
        if self.code_reachability.state.is_unknown() {
            details.push((
                RiskDimension::CodeReachability,
                "no code analysis observed the subject: code reachability is not known, and it is not claimed either way".to_string(),
            ));
        }
        if self.exposure.state.is_unknown() {
            let lapsed = self.exposure.statements_lapsed.len();
            if lapsed > 0 {
                details.push((
                    RiskDimension::Exposure,
                    format!(
                        "no statement is in force: the {lapsed} lapsed acceptance(s) do not speak for the subject anymore, and what they declared does not count"
                    ),
                ));
            } else {
                details.push((
                    RiskDimension::Exposure,
                    "no statement about exposure is in force: the exposure is not known, and it is not claimed to be safe".to_string(),
                ));
            }
        }
        details
    }
}

/// The criteria of the attention order, stated as the first reason of
/// every report.
pub const ATTENTION_CRITERIA: &str = "the order of attention attends first what contradicts safety (an observed exposure, criticals measured through dependency paths), then what is only partly covered, then the dated signals of the feeds newest first, and last what is not known";

#[cfg(test)]
mod tests {
    use super::*;

    /// A report nobody measured says unknown everywhere, and the
    /// reasons say so instead of producing a zero.
    #[test]
    fn an_unmeasured_report_is_unknown_everywhere_and_says_so() {
        let report = ContextualRisk::unmeasured();
        assert_eq!(report.version, RISK_CONTEXT_VERSION);
        assert_eq!(report.dependency.state, DimensionState::Unknown);
        assert_eq!(report.dependency.criticals, None);
        assert_eq!(report.code_reachability.state, DimensionState::Unknown);
        assert_eq!(report.exposure.state, DimensionState::Unknown);
        assert_eq!(report.exposure.observed, None);
        let details: Vec<&str> = report
            .reasons
            .iter()
            .map(|reason| reason.detail.as_str())
            .collect();
        assert!(details
            .iter()
            .any(|detail| detail.contains("not measured") && detail.contains("not a zero")));
        assert!(details
            .iter()
            .any(|detail| detail.contains("not claimed to be safe")));
    }

    /// The reasons of a report start with the criteria of the order.
    #[test]
    fn the_first_reason_states_the_criteria_of_the_order() {
        let report = ContextualRisk::unmeasured();
        assert_eq!(
            report.reasons.first().map(|reason| reason.detail.as_str()),
            Some(ATTENTION_CRITERIA)
        );
    }

    /// The report roundtrips through its serialization, and the wire
    /// keeps the names the contract declared.
    #[test]
    fn the_report_roundtrips_through_serialization() {
        let report = ContextualRisk::unmeasured();
        let text = serde_json::to_string(&report).expect("the report serializes");
        let back: ContextualRisk =
            serde_json::from_str(&text).expect("the report deserializes");
        assert_eq!(back, report);
        assert!(text.contains("\"version\":\"2.0.0\""));
        assert!(text.contains("\"code_reachability\""));
    }
}
