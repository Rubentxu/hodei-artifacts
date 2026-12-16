//! The decision, and the evaluation that produces it.
//!
//! A decision is **immutable**. It is written once, when it is made, and it
//! keeps saying what it said: the outcome, the reason codes, the versions
//! of everything that took part in it, and the evidence that was used.
//!
//! The evaluation is deterministic. The same context and the same policy
//! give the same decision, every time, on any machine. That is what makes
//! the decision reproducible, and it is what lets a policy be changed
//! without rewriting the past.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::context::TrustContext;
use crate::policy::{OnFailure, RequirementKind, TrustPolicy};
use crate::reasons::ReasonCode;

/// How a decision came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Outcome {
    /// The promotion may go ahead.
    Allow,
    /// The promotion may not go ahead.
    Deny,
    /// The promotion may go ahead, and there is something to say about it.
    ///
    /// `WARN` is not an `Allow` in disguise: the target workflow decides
    /// explicitly whether a warning can advance, and a decision that
    /// warned and advanced anyway says so in its trace.
    Warn,
    /// The promotion needs somebody's approval.
    ///
    /// The canonical spelling on the wire is `REQUIRE_APPROVAL`. The
    /// joined spelling stays accepted on input only, because decision
    /// payloads persisted before this rename carry it and are read back
    /// through this same derivation.
    #[serde(rename = "REQUIRE_APPROVAL", alias = "REQUIREAPPROVAL")]
    RequireApproval,
    /// The promotion could not be decided.
    ///
    /// This is not the same as a refusal. A refusal says "the criteria
    /// were not met"; this says "the criteria were never looked at",
    /// because a mandatory input was not there. The two are told apart
    /// because they lead to different places: one waits for an approval,
    /// the other waits for the evidence.
    Indeterminate,
}

impl Outcome {
    /// Whether the outcome lets the promotion go ahead on its own.
    pub fn advances(&self) -> bool {
        matches!(self, Self::Allow)
    }

    /// The name of the outcome.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Allow => "ALLOW",
            Self::Deny => "DENY",
            Self::Warn => "WARN",
            Self::RequireApproval => "REQUIRE_APPROVAL",
            Self::Indeterminate => "INDETERMINATE",
        }
    }
}

/// What happened to one requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequirementOutcome {
    /// The name of the requirement.
    pub requirement: String,
    /// Whether it was met.
    pub satisfied: bool,
    /// Why it was not met.
    pub reason: Option<ReasonCode>,
    /// The exception that was used, if there was one.
    pub exception: Option<String>,
}

/// The decision of a trust evaluation.
///
/// It carries everything that a reader needs to replay it: the outcome,
/// the reason codes, the version of the context builder, the version of
/// the policy and of its schema, the hash of the capsule, and the evidence
/// that was used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustDecision {
    /// How it came out.
    pub outcome: Outcome,
    /// Why, in codes.
    pub reasons: Vec<ReasonCode>,
    /// What happened to each requirement.
    pub requirements: Vec<RequirementOutcome>,
    /// The version of the builder of the context.
    pub context_version: String,
    /// The identifier of the policy set.
    pub policy_id: String,
    /// The version of the policy set.
    pub policy_version: String,
    /// The version of the schema of the policy set.
    pub schema_version: String,
    /// The hash of the capsule the decision was measured against.
    pub capsule_hash: Option<String>,
    /// The identifiers of the evidence that was used.
    pub evidence_ids: Vec<String>,
    /// The version of the risk the decision was measured against.
    ///
    /// The decision says which policy and which evidence it read, and a
    /// replay that did not know the version of the risk feed would be a
    /// replay against a world that is not the one that was judged.
    pub risk_version: u64,
    /// The moment the decision was made.
    pub decided_at: DateTime<Utc>,
}

impl TrustDecision {
    /// Whether the decision lets the promotion go ahead on its own.
    pub fn advances(&self) -> bool {
        self.outcome.advances()
    }

    /// Whether the decision carries a reason.
    pub fn has_reason(&self, reason: ReasonCode) -> bool {
        self.reasons.contains(&reason)
    }
}

/// Evaluates a policy against a context.
///
/// The result is a decision and nothing else: it does not change the
/// context, it does not change the policy, and it does not go and look for
/// anything. Everything it says was in the two things it was given.
pub fn evaluate(context: &TrustContext, policy: &TrustPolicy) -> TrustDecision {
    let mut reasons: Vec<ReasonCode> = Vec::new();
    let mut outcomes: Vec<RequirementOutcome> = Vec::new();
    let mut blocking = false;
    let mut needs_approval = false;
    let mut warned = false;

    for requirement in &policy.requirements {
        let reading = read(&requirement.kind, context);

        if reading.satisfied {
            outcomes.push(RequirementOutcome {
                requirement: requirement.name(),
                satisfied: true,
                reason: None,
                exception: None,
            });
            continue;
        }

        // An exception may waive the requirement, and it has to be the one
        // that was named, it has to be active and it has to apply to this
        // subject. An exception that expired cannot be reused.
        let waived = requirement.overridable_by.as_ref().and_then(|name| {
            context.exceptions.iter().find(|exception| {
                &exception.name == name && exception.is_active_at(context.assembled_at)
            })
        });

        if let Some(exception) = waived {
            outcomes.push(RequirementOutcome {
                requirement: requirement.name(),
                satisfied: true,
                reason: None,
                exception: Some(exception.id.clone()),
            });
            reasons.push(ReasonCode::ExceptionApplied);
            warned = true;
            continue;
        }

        let reason = reading.reason.unwrap_or(ReasonCode::EvidenceMissing);
        reasons.push(reason);
        match requirement.on_failure {
            OnFailure::Deny => blocking = true,
            OnFailure::RequireApproval => needs_approval = true,
        }
        outcomes.push(RequirementOutcome {
            requirement: requirement.name(),
            satisfied: false,
            reason: Some(reason),
            exception: None,
        });
    }

    let outcome = if blocking {
        Outcome::Deny
    } else if needs_approval {
        Outcome::RequireApproval
    } else if warned {
        Outcome::Warn
    } else {
        Outcome::Allow
    };

    TrustDecision {
        outcome,
        reasons,
        requirements: outcomes,
        context_version: context.version.clone(),
        policy_id: policy.id.clone(),
        policy_version: policy.version.clone(),
        schema_version: policy.schema_version.clone(),
        capsule_hash: context.capsule_hash.clone(),
        evidence_ids: context.evidence_ids.clone(),
        risk_version: context.risk.risk_version,
        decided_at: context.assembled_at,
    }
}

/// What the reading of a requirement found.
struct Reading {
    satisfied: bool,
    reason: Option<ReasonCode>,
}

/// Reads a requirement against the context.
fn read(kind: &RequirementKind, context: &TrustContext) -> Reading {
    match kind {
        RequirementKind::Dimension { dimension, accepts } => match context.state_of(dimension) {
            // The dimension is not in the context at all: there is no
            // evidence for it, and that is an absence and not a state that
            // happens to be bad.
            None => Reading {
                satisfied: false,
                reason: Some(missing_reason(dimension)),
            },
            Some(state) if accepts.contains(&state) => Reading {
                satisfied: true,
                reason: None,
            },
            Some(state) => Reading {
                satisfied: false,
                reason: Some(state_reason(dimension, state)),
            },
        },
        RequirementKind::NoReachableCriticalVulnerability => {
            if context.risk.critical_reachable > 0 {
                Reading {
                    satisfied: false,
                    reason: Some(ReasonCode::RiskReachableCriticalVulnerability),
                }
            // The absence of criticals is a fact about the world, and a
            // world the feed never looked at does not grant it: UNKNOWN
            // is not zero.
            } else if !context.risk.established {
                Reading {
                    satisfied: false,
                    reason: Some(ReasonCode::RiskUnknown),
                }
            } else {
                Reading {
                    satisfied: true,
                    reason: None,
                }
            }
        }
        RequirementKind::RiskEstablished => {
            if context.risk.established {
                Reading {
                    satisfied: true,
                    reason: None,
                }
            } else {
                Reading {
                    satisfied: false,
                    reason: Some(ReasonCode::RiskUnknown),
                }
            }
        }
        RequirementKind::ExposureAtMost { exposure } => {
            if context.risk.exposure == *exposure {
                Reading {
                    satisfied: false,
                    reason: Some(ReasonCode::RiskPolicyBlocking),
                }
            } else {
                Reading {
                    satisfied: true,
                    reason: None,
                }
            }
        }
    }
}

/// The reason of a dimension that is not there.
fn missing_reason(dimension: &hodei_evidence::domain::capsule::DimensionName) -> ReasonCode {
    use hodei_evidence::domain::capsule::DimensionName;
    match dimension {
        DimensionName::InventoryCompleteness => ReasonCode::TrustSbomMissing,
        DimensionName::BuildProvenance => ReasonCode::TrustProvenanceMissing,
        DimensionName::SignatureState => ReasonCode::TrustSignatureMissing,
        DimensionName::Integrity => ReasonCode::TrustIntegrityMissing,
        _ => ReasonCode::EvidenceMissing,
    }
}

/// The reason of a dimension that is there and does not hold.
fn state_reason(
    dimension: &hodei_evidence::domain::capsule::DimensionName,
    state: hodei_evidence::domain::capsule::DimensionState,
) -> ReasonCode {
    use hodei_evidence::domain::capsule::{DimensionName, DimensionState};
    match (dimension, state) {
        (_, DimensionState::Invalid) => match dimension {
            DimensionName::BuildProvenance => ReasonCode::TrustProvenanceInvalid,
            DimensionName::Integrity => ReasonCode::TrustIntegrityInvalid,
            _ => ReasonCode::TrustEvidenceContradictory,
        },
        (_, DimensionState::Unverified) => ReasonCode::TrustSignatureUnverified,
        (_, DimensionState::Stale) => ReasonCode::EvidenceStale,
        (_, DimensionState::Contradictory) => ReasonCode::TrustEvidenceContradictory,
        (_, DimensionState::Partial) => ReasonCode::TrustInventoryIncomplete,
        (_, DimensionState::Missing) => missing_reason(dimension),
        _ => ReasonCode::EvidenceMissing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_spellings_parse_to_one_outcome_that_serializes_canonically() {
        for spelling in ["REQUIRE_APPROVAL", "REQUIREAPPROVAL"] {
            let outcome: Outcome = serde_json::from_value(serde_json::json!(spelling)).unwrap();
            assert_eq!(outcome, Outcome::RequireApproval);
            assert!(!outcome.advances());
            assert_eq!(outcome.as_str(), "REQUIRE_APPROVAL");
            assert_eq!(
                serde_json::to_string(&outcome).unwrap(),
                "\"REQUIRE_APPROVAL\"",
                "the joined spelling is input-only: {spelling}"
            );
        }
    }

    #[test]
    fn approval_payload_serializes_with_the_canonical_spelling() {
        let payload = r#"{"outcome":"REQUIRE_APPROVAL","reasons":[],"requirements":[],"context_version":"v1","policy_id":"approval","policy_version":"1","schema_version":"1","capsule_hash":null,"evidence_ids":[],"risk_version":7,"decided_at":"2026-12-11T00:00:00Z"}"#;
        let original: TrustDecision = serde_json::from_str(payload).unwrap();
        assert_eq!(serde_json::to_string(&original).unwrap(), payload);
        assert!(!original.advances());
        // A payload persisted with the joined spelling still reads, and
        // comes back out in the canonical one.
        let stored = payload.replace("\"REQUIRE_APPROVAL\"", "\"REQUIREAPPROVAL\"");
        let from_stored: TrustDecision = serde_json::from_str(&stored).unwrap();
        assert_eq!(from_stored, original);
        assert_eq!(serde_json::to_string(&from_stored).unwrap(), payload);
        assert_eq!(from_stored.outcome.as_str(), "REQUIRE_APPROVAL");
    }

    #[test]
    fn approval_alias_keeps_other_outcomes_and_invalid_values_distinct() {
        for (spelling, expected) in [
            ("ALLOW", Outcome::Allow),
            ("DENY", Outcome::Deny),
            ("WARN", Outcome::Warn),
            ("INDETERMINATE", Outcome::Indeterminate),
        ] {
            let outcome: Outcome = serde_json::from_value(serde_json::json!(spelling)).unwrap();
            assert_eq!(outcome, expected);
            assert_ne!(outcome, Outcome::RequireApproval);
            assert_eq!(outcome.advances(), outcome == Outcome::Allow);
            assert_eq!(serde_json::to_value(outcome).unwrap(), spelling);
        }
        for spelling in [
            "APPROVED",
            "APPROVAL",
            "require_approval",
            "RequireApproval",
            "REQUIRE__APPROVAL",
            "REQUIRE-APPROVAL",
            "REQUIRE APPROVAL",
            "REQUIRE_APPROVAL ",
            "",
        ] {
            assert!(
                serde_json::from_value::<Outcome>(serde_json::json!(spelling)).is_err(),
                "{spelling}"
            );
        }
    }

    #[test]
    fn a_warning_is_not_an_allow() {
        assert!(!Outcome::Warn.advances());
        assert!(!Outcome::RequireApproval.advances());
        assert!(Outcome::Allow.advances());
    }
}
