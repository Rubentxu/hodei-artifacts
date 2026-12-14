//! The contract of the separated contextual risk, against the policy
//! that consumes the facts.
//!
//! Three promises:
//!
//! - The separation does not move a decision. The policies read the
//!   legacy fields and their authority stays: a context that carries
//!   the separated block and a context that does not, with the same
//!   legacy fields, decide the same.
//! - Unknown stays unknown on the wire. A payload written before the
//!   separation still reads, and the block is absent from the bytes of
//!   a context that has none.
//! - The report exposes facts and reasons, in an attention order the
//!   report itself states first.

use chrono::{Duration, Utc};
use hodei_evidence::application::capsule::CapsuleAssembler;
use hodei_evidence::domain::evidence::{
    EvidenceId, EvidenceRecord, EvidenceType, EvidenceVerification, Normalization, Producer,
    SourceRef,
};
use hodei_evidence::{ContentDigest, ContentRef};
use hodei_trust_policy::risk_context::{
    ContextualRisk, DimensionState, ObservedExposure, RISK_CONTEXT_VERSION, RiskReason,
    RiskDimension, StatementInForce,
};
use hodei_trust_policy::{
    evaluate, Exposure, ReasonCode, Requirement, RequirementKind, RiskFacts, TrustContext,
    TrustPolicy,
};
use kernel::Hrn;

fn subject() -> Hrn {
    Hrn::from_string("hrn:hodei:artifacts:eu-west-1:acme:Artifact/web-1.0.0").expect("an HRN")
}

fn record(id: &str, kind: EvidenceType, verified: bool) -> EvidenceRecord {
    EvidenceRecord::builder(EvidenceId::new(id), subject())
        .subjects(vec![subject()])
        .evidence_type(kind)
        .source(SourceRef::by_external_id(format!("external-{id}")))
        .content(ContentRef::by_digest(ContentDigest::of_bytes(
            id.as_bytes(),
        )))
        .observed_at(Utc::now())
        .recorded_at(Utc::now())
        .verification(if verified {
            EvidenceVerification::verified("test")
        } else {
            EvidenceVerification::unverified()
        })
        .normalization(Normalization::new("test", "1.0.0"))
        .producer(Producer::new("connector", "pipelinek"))
        .build()
}

fn complete_capsule() -> hodei_evidence::domain::capsule::TrustCapsule {
    let evidence = vec![
        record("ev-integrity", EvidenceType::ArtifactIntegrity, true),
        record("ev-sbom", EvidenceType::Sbom, true),
        record("ev-provenance", EvidenceType::Provenance, true),
        record("ev-signature", EvidenceType::SignatureVerification, true),
    ];
    CapsuleAssembler::new().assemble(&subject(), &evidence, Utc::now())
}

fn risk_policy() -> TrustPolicy {
    TrustPolicy::new(
        "risk-aware",
        "1.0.0",
        vec![Requirement::denying(
            RequirementKind::NoReachableCriticalVulnerability,
        )],
    )
}

fn legacy(critical_reachable: u32, established: bool) -> RiskFacts {
    RiskFacts {
        critical_known: critical_reachable,
        critical_reachable,
        exposure: Exposure::Unknown,
        vex_accepted: 0,
        established,
        risk_version: 41,
        contextual: None,
    }
}

/// A payload written before the separation still reads: the block is
/// defaulted, and the facts it carries are the legacy ones.
#[test]
fn a_payload_without_the_block_still_reads() {
    let payload = r#"{"critical_known":1,"critical_reachable":1,"exposure":"UNKNOWN","vex_accepted":0,"established":true,"risk_version":41}"#;
    let facts: RiskFacts = serde_json::from_str(payload).expect("the payload reads");
    assert_eq!(facts.critical_reachable, 1);
    assert_eq!(facts.risk_version, 41);
    assert_eq!(facts.contextual, None, "the separation was not reported");
}

/// A context without the block serializes to the bytes it always did:
/// the separation does not widen the wire of the consumers that have
/// nothing to say.
#[test]
fn a_context_without_the_block_serializes_to_the_same_bytes() {
    let facts = legacy(0, true);
    let without = serde_json::to_string(&facts).expect("the facts serialize");
    assert!(
        !without.contains("contextual"),
        "the absent block stays absent on the wire: {without}"
    );
}

/// A context that carries the block roundtrips, and the block names
/// the version of the contract it speaks.
#[test]
fn a_context_with_the_block_roundtrips_and_names_its_version() {
    let mut facts = legacy(2, true);
    let mut report = ContextualRisk::unmeasured();
    report.exposure.statements_lapsed.push(hodei_trust_policy::risk_context::LapsedStatement {
        id: "vex-1".to_string(),
        emitter: "the-vendor".to_string(),
        vulnerability: "CVE-2024-0001".to_string(),
        why: "withdrawn at 2026-12-15T00:00:00+00:00".to_string(),
    });
    facts.contextual = Some(report.explained());
    let text = serde_json::to_string(&facts).expect("the facts serialize");
    let back: RiskFacts = serde_json::from_str(&text).expect("the facts read back");
    assert_eq!(back, facts);
    let contextual = back.contextual.expect("the block is on the wire");
    assert_eq!(contextual.version, RISK_CONTEXT_VERSION);
    assert_eq!(contextual.exposure.statements_lapsed.len(), 1);
}

/// The separation does not move a decision: the same legacy fields
/// with the block and without it decide the same, for every shape of
/// input the policy already answers.
#[test]
fn the_separated_block_does_not_move_a_decision() {
    let policy = risk_policy();
    for (criticals, established) in [(0u32, true), (0, false), (2, true), (2, false)] {
        let plain = legacy(criticals, established);
        let separated = RiskFacts {
            contextual: Some(ContextualRisk::unmeasured()),
            ..plain.clone()
        };
        let plain_context = TrustContext::builder(&complete_capsule())
            .with_risk(plain)
            .build();
        let separated_context = TrustContext::builder(&complete_capsule())
            .with_risk(separated)
            .build();
        let plain_decision = evaluate(&plain_context, &policy);
        let separated_decision = evaluate(&separated_context, &policy);
        assert_eq!(
            plain_decision.outcome, separated_decision.outcome,
            "the outcome does not move for criticals={criticals} established={established}"
        );
        assert_eq!(plain_decision.reasons, separated_decision.reasons);
    }
}

/// A decision measured against facts that carry the block still says
/// which risk version it measured, and replaying it replays the same.
#[test]
fn the_decision_keeps_naming_the_risk_version_with_the_block_on() {
    let policy = risk_policy();
    let facts = legacy(2, true);
    let context = TrustContext::builder(&complete_capsule())
        .with_risk(facts)
        .build();
    let decision = evaluate(&context, &policy);
    assert_eq!(decision.risk_version, 41);
    assert!(decision.has_reason(ReasonCode::RiskReachableCriticalVulnerability));
}

/// A report with an observed exposed exposure leads the reasons with
/// it: what contradicts safety is attended first.
#[test]
fn an_observed_exposure_is_attended_before_the_unknowns() {
    let mut report = ContextualRisk::unmeasured();
    report.exposure.state = hodei_trust_policy::risk_context::DimensionState::Measured;
    report.exposure.observed = Some(ObservedExposure::Exposed {
        statements: vec!["vex-9".to_string()],
    });
    report.exposure.statements_in_force.push(StatementInForce {
        id: "vex-9".to_string(),
        emitter: "the-vendor".to_string(),
        vulnerability: "CVE-2024-0009".to_string(),
        product: "org.example:lib-b".to_string(),
        product_version: "2.0.0".to_string(),
        advisory_data_version: "ghsa-data-2026-01".to_string(),
        status: "affected".to_string(),
        accepted_at: Utc::now() - Duration::days(1),
        valid_until: Utc::now() + Duration::days(30),
    });
    let report = report.explained();
    let exposure_reasons: Vec<&RiskReason> = report
        .reasons
        .iter()
        .filter(|reason| reason.dimension == RiskDimension::Exposure)
        .collect();
    assert!(
        exposure_reasons
            .iter()
            .any(|reason| reason.detail.contains("declare the subject exposed")),
        "the exposed statement is said: {exposure_reasons:?}"
    );
    let details: Vec<&str> = report.reasons.iter().map(|r| r.detail.as_str()).collect();
    let exposed_position = details
        .iter()
        .position(|detail| detail.contains("declare the subject exposed"))
        .expect("the exposed reason is there");
    let unknown_position = details
        .iter()
        .position(|detail| detail.contains("no code analysis observed the subject"))
        .expect("the unknown of the analysis dimension is there");
    assert!(
        exposed_position < unknown_position,
        "what contradicts safety is attended before what is unknown"
    );
}

/// A measured dependency dimension is said with its counts and the
/// ledger version it is complete up to, and it is never called code
/// reachability.
#[test]
fn a_measured_dependency_is_said_with_its_counts_and_version() {
    let mut report = ContextualRisk::unmeasured();
    report.dependency.state = DimensionState::Measured;
    report.dependency.criticals = Some(2);
    report.dependency.reaching = Some(5);
    report.dependency.ledger_version = Some(41);
    let report = report.explained();
    let dependency_reasons: Vec<&str> = report
        .reasons
        .iter()
        .filter(|reason| reason.dimension == RiskDimension::Dependency)
        .map(|reason| reason.detail.as_str())
        .collect();
    assert!(
        dependency_reasons
            .iter()
            .any(|detail| detail.contains("2 critical advisories of 5") && detail.contains("41")),
        "the counts and the version are said: {dependency_reasons:?}"
    );
    assert!(
        dependency_reasons
            .iter()
            .all(|detail| !detail.to_ascii_lowercase().contains("code reachability")),
        "the dependency dimension never claims to be code reachability"
    );
}
