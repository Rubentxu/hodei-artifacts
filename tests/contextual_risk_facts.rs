//! The contextual adapter: the separated report built from what the
//! platform actually holds.
//!
//! The honesty the adapter owes:
//!
//! - A subject nobody measured says UNKNOWN, with no counts: the
//!   absence of a measurement is not a zero, and the adapter does not
//!   manufacture one.
//! - A partial reading is presented as partial, and a fresh feed does
//!   not dress it as a whole one.
//! - A statement is only accepted with an emitter, a subject, a scope,
//!   the versions it was checked against and a live validity; a
//!   withdrawal takes it out of the result.
//! - The legacy translation and the decisions do not move.

use chrono::{Duration, Utc};
use hodei_evidence::application::capsule::CapsuleAssembler;
use hodei_evidence::domain::evidence::{
    EvidenceId, EvidenceRecord, EvidenceType, EvidenceVerification, Normalization, Producer,
    SourceRef,
};
use hodei_evidence::{ContentDigest, ContentRef};
use hodei_reachability::{AnalyzerIdentity, CallEdge, CodeIdentity, Coverage, Limitation};
use hodei_reachability::ReachabilityEvidence;
use hodei_risk::vex::{VexStatus, VexStatement, VexJustification, accept_vex};
use hodei_risk_storage::impact_view::ImpactRow;
use hodei_risk_storage::subject_risk::{
    AdvisoryCatalog, AdvisorySeverity, FactsCoverage, SubjectFacts, facts_from,
};
use hodei_trust_policy::risk_context::{DimensionState, ObservedExposure, RiskCoverage};
use hodei_trust_policy::{evaluate, Requirement, RequirementKind, TrustPolicy};
use hodei_artifacts_api::risk_facts::{
    ContextualInputs, ExploitationSignals, SignalTable, contextual_report,
    to_trust_facts, to_trust_facts_with_context,
};
use kernel::Hrn;

fn now() -> chrono::DateTime<Utc> {
    Utc::now()
}

fn advisory(hrn: &str) -> ImpactRow {
    ImpactRow {
        tenant: "hrn:hodei:artifacts:eu-west-1:acme:Account/acme".to_string(),
        advisory: hrn.to_string(),
        subject: "hrn:hodei:artifacts:eu-west-1:acme:Artifact/web".to_string(),
        kind: "artifact".to_string(),
        depth: 1,
        updated_at: now(),
    }
}

fn catalog_with(severities: impl IntoIterator<Item = (&'static str, AdvisorySeverity)>) -> impl AdvisoryCatalog {
    let entries: Vec<(String, AdvisorySeverity)> = severities
        .into_iter()
        .map(|(name, severity)| (format!("hrn:hodei:artifacts:eu-west-1:acme:Vulnerability/{name}"), severity))
        .collect();
    hodei_risk_storage::subject_risk::MemoryCatalog::new(entries)
}

fn established_facts() -> SubjectFacts {
    let rows = vec![
        advisory("hrn:hodei:artifacts:eu-west-1:acme:Vulnerability/GHSA-1"),
        advisory("hrn:hodei:artifacts:eu-west-1:acme:Vulnerability/GHSA-2"),
    ];
    let catalog = catalog_with([
        ("GHSA-1", AdvisorySeverity::Critical),
        ("GHSA-2", AdvisorySeverity::Other),
    ]);
    facts_from(&rows, true, 41, &catalog)
}

fn a_verified_statement(id: &str, vulnerability: &str) -> VexStatement {
    let mut statement = VexStatement::not_affected(id, "org.example:lib-b", VexStatus::NotAffected, true);
    statement.vulnerability = vulnerability.to_string();
    statement.justification = Some(VexJustification::VulnerableCodeNotPresent);
    statement.author = Some("the-vendor".to_string());
    statement
}

fn an_accepted_statement(id: &str, vulnerability: &str) -> hodei_risk::vex::VexAcceptance {
    accept_vex(
        a_verified_statement(id, vulnerability),
        vulnerability,
        "org.example:lib-b",
        "2.0.0",
        "ghsa-data-2026-01",
        Some(now() + Duration::days(30)),
        Some(&["the-vendor"]),
        now(),
    )
    .expect("the statement is accepted")
}

fn a_partial_evidence() -> ReachabilityEvidence {
    let symbol = CodeIdentity::new("app", "src/main.rs", "run");
    ReachabilityEvidence::new(
        "ev-1",
        AnalyzerIdentity::new("the-analyser", "1.2.3"),
        Coverage::partial("rev-7", vec!["app".to_string()]),
        vec![symbol.clone()],
        vec![CallEdge {
            from: symbol.clone(),
            to: CodeIdentity::new("lib", "src/lib.rs", "parse"),
        }],
        now(),
    )
    .with_limitation(Limitation::DynamicDispatch)
}

fn inputs<'a>(
    acceptances: &'a [hodei_risk::vex::VexAcceptance],
    evidence: &'a [ReachabilityEvidence],
    signals: &'a dyn ExploitationSignals,
) -> ContextualInputs<'a> {
    ContextualInputs {
        vex_acceptances: acceptances,
        reachability_evidence: evidence,
        signals,
    }
}

/// The dimensions are said separately: what the dependency view
/// measured, what the analyses observed, what the statements say --
/// and a dimension nobody holds anything for stays unknown.
#[test]
fn the_dimensions_are_said_separately_and_the_unmeasured_stay_unknown() {
    let facts = established_facts();
    let acceptances = [];
    let evidence = [];
    let signals = SignalTable::new();
    let report = contextual_report(&facts, &inputs(&acceptances, &evidence, &signals), now());

    assert_eq!(report.version, hodei_trust_policy::risk_context::RISK_CONTEXT_VERSION);
    assert_eq!(report.dependency.state, DimensionState::Measured);
    assert_eq!(report.dependency.criticals, Some(1));
    assert_eq!(report.dependency.reaching, Some(2));
    assert_eq!(
        report.dependency.advisories,
        vec![
            "hrn:hodei:artifacts:eu-west-1:acme:Vulnerability/GHSA-1".to_string(),
            "hrn:hodei:artifacts:eu-west-1:acme:Vulnerability/GHSA-2".to_string(),
        ],
        "what reaches the subject is named, not only counted"
    );
    assert_eq!(report.dependency.coverage, RiskCoverage::Complete);
    assert_eq!(report.code_reachability.state, DimensionState::Unknown);
    assert_eq!(report.code_reachability.observed, Vec::new());
    assert_eq!(report.exposure.state, DimensionState::Unknown);
    assert_eq!(report.exposure.observed, None);
}

/// A subject nobody measured says UNKNOWN with no counts, and the
/// reasons say the absence of a measurement is not a zero.
#[test]
fn a_subject_nobody_measured_says_unknown_and_not_a_zero() {
    let facts = SubjectFacts::unknown();
    let acceptances = [];
    let evidence = [];
    let signals = SignalTable::new();
    let report = contextual_report(&facts, &inputs(&acceptances, &evidence, &signals), now());

    assert_eq!(report.dependency.state, DimensionState::Unknown);
    assert_eq!(report.dependency.criticals, None);
    assert_eq!(report.dependency.reaching, None);
    assert_eq!(report.dependency.coverage, RiskCoverage::Unmeasured);
    let details: Vec<&str> = report.reasons.iter().map(|r| r.detail.as_str()).collect();
    assert!(
        details
            .iter()
            .any(|d| d.contains("not measured") && d.contains("not a zero")),
        "the reason says the absence is not a zero: {details:?}"
    );
}

/// A reading that answered something but not whole is presented as
/// partial, and a fresh feed does not dress it as whole: the signals
/// are listed as facts of the feeds, and they lift no coverage.
#[test]
fn a_partial_view_stays_partial_even_with_fresh_signals() {
    let rows = vec![
        advisory("hrn:hodei:artifacts:eu-west-1:acme:Vulnerability/GHSA-1"),
        advisory("hrn:hodei:artifacts:eu-west-1:acme:Vulnerability/GHSA-3"),
    ];
    // GHSA-3 is one of the advisories that reach the subject and whose
    // severity nobody knows: exactly the reason an answer is partial.
    let catalog = catalog_with([("GHSA-1", AdvisorySeverity::Critical)]);
    let facts = facts_from(&rows, false, 41, &catalog);
    assert_eq!(facts.coverage, FactsCoverage::SeverityUnknown);
    assert!(!facts.established);

    let mut signals = SignalTable::new();
    signals.record(hodei_trust_policy::risk_context::DatedSignal {
        source: "kev".to_string(),
        advisory: "CVE-2024-0001".to_string(),
        observed_at: now(),
        detail: "added to the catalogue".to_string(),
    });

    let acceptances = [];
    let evidence = [];
    let report = contextual_report(&facts, &inputs(&acceptances, &evidence, &signals), now());

    assert_eq!(
        report.dependency.state, DimensionState::Partial,
        "a partial reading is not presented as measured"
    );
    let missing = match &report.dependency.coverage {
        RiskCoverage::Partial { missing } => missing.clone(),
        other => panic!("the coverage is partial, not {other:?}"),
    };
    assert!(
        missing
            .iter()
            .any(|m| m.contains("no known severity")),
        "the partial answer names what it did not cover: {missing:?}"
    );
    assert_eq!(
        report.dependency.criticals,
        Some(1),
        "the counts the view had are said, as partial counts"
    );
    assert_eq!(
        report.code_reachability.state, DimensionState::Unknown,
        "a fresh feed does not measure the code"
    );
    assert_eq!(
        report.exposure.state, DimensionState::Unknown,
        "a fresh feed does not measure the exposure"
    );
    assert_eq!(report.signals.len(), 1, "the signal is listed, as a fact of the feed");
    let details: Vec<&str> = report.reasons.iter().map(|r| r.detail.as_str()).collect();
    assert!(
        details
            .iter()
            .any(|d| d.contains("covers only part of the question")),
        "the partial answer is attended as partial: {details:?}"
    );
}

/// A code analysis with partial coverage and limitations is a partial
/// answer, never a proof of absence.
#[test]
fn a_partial_analysis_is_presented_as_partial_and_names_its_limits() {
    let facts = SubjectFacts::unknown();
    let acceptances = [];
    let evidence = vec![a_partial_evidence()];
    let signals = SignalTable::new();
    let report = contextual_report(&facts, &inputs(&acceptances, &evidence, &signals), now());

    assert_eq!(report.code_reachability.state, DimensionState::Partial);
    let observed = report.code_reachability.observed.first().expect("the observation is there");
    assert_eq!(observed.analyzer, "the-analyser");
    assert_eq!(observed.analyzer_version, "1.2.3");
    assert_eq!(observed.source_revision, "rev-7");
    assert!(!observed.complete_coverage);
    assert!(observed.limitations.iter().any(|l| l == "dynamic_dispatch"));
    let missing = match &report.code_reachability.coverage {
        RiskCoverage::Partial { missing } => missing.clone(),
        other => panic!("the coverage is partial, not {other:?}"),
    };
    assert!(
        missing.iter().any(|m| m.contains("did not cover all the code")),
        "the partial analysis names what it left out: {missing:?}"
    );
}

/// A statement is only accepted with an emitter, a subject, a scope and
/// a live validity: no horizon, no acceptance; an expired horizon, no
/// acceptance; an unverified statement, no acceptance.
#[test]
fn a_statement_without_a_live_validity_is_never_accepted() {
    let no_horizon = accept_vex(
        a_verified_statement("vex-1", "CVE-2024-0001"),
        "CVE-2024-0001",
        "org.example:lib-b",
        "2.0.0",
        "ghsa-data-2026-01",
        None,
        Some(&["the-vendor"]),
        now(),
    )
    .expect_err("the acceptance is refused");
    assert!(
        no_horizon
            .iter()
            .any(|reason| reason.contains("carries no validity")),
        "the refusal names the missing validity: {no_horizon:?}"
    );

    let expired = accept_vex(
        a_verified_statement("vex-1", "CVE-2024-0001"),
        "CVE-2024-0001",
        "org.example:lib-b",
        "2.0.0",
        "ghsa-data-2026-01",
        Some(now() - Duration::days(1)),
        Some(&["the-vendor"]),
        now(),
    )
    .expect_err("the acceptance is refused");
    assert!(expired.iter().any(|reason| reason.contains("validity of the statement ended")));

    let mut unverified = a_verified_statement("vex-1", "CVE-2024-0001");
    unverified.verified = false;
    let unverified = accept_vex(
        unverified,
        "CVE-2024-0001",
        "org.example:lib-b",
        "2.0.0",
        "ghsa-data-2026-01",
        Some(now() + Duration::days(30)),
        Some(&["the-vendor"]),
        now(),
    )
    .expect_err("the acceptance is refused");
    assert!(unverified.iter().any(|reason| reason.contains("not verified")));
}

/// An acceptance that is in force speaks: the exposure dimension says
/// what the statement declares, with the versions it was checked
/// against and the horizon it carries.
#[test]
fn a_statement_in_force_says_what_it_declares() {
    let facts = SubjectFacts::unknown();
    let acceptance = an_accepted_statement("vex-1", "CVE-2024-0001");
    let evidence = [];
    let signals = SignalTable::new();
    let report = contextual_report(&facts, &inputs(&[acceptance], &evidence, &signals), now());

    assert_eq!(report.exposure.state, DimensionState::Measured);
    assert_eq!(
        report.exposure.observed,
        Some(ObservedExposure::NotExposed {
            statements: vec!["vex-1".to_string()],
        })
    );
    let in_force = report.exposure.statements_in_force.first().expect("the statement is there");
    assert_eq!(in_force.emitter, "the-vendor");
    assert_eq!(in_force.vulnerability, "CVE-2024-0001");
    assert_eq!(in_force.product_version, "2.0.0");
    assert_eq!(in_force.advisory_data_version, "ghsa-data-2026-01");
    assert_eq!(in_force.status, "not_affected");
    let source = report.exposure.sources.first().expect("the source is there");
    assert_eq!(
        source.advisory_data_version.as_deref(),
        Some("ghsa-data-2026-01"),
        "the source names the version of the data it read"
    );
}

/// A withdrawal updates the result: the statement moves to the lapsed,
/// what it declared stops counting, and the report says when it
/// happened. An expired acceptance is the same kind of update.
#[test]
fn a_withdrawal_updates_the_result() {
    let facts = SubjectFacts::unknown();
    let evidence = [];
    let signals = SignalTable::new();

    let mut acceptance = an_accepted_statement("vex-1", "CVE-2024-0001");
    let before = contextual_report(&facts, &inputs(std::slice::from_ref(&acceptance), &evidence, &signals), now());
    assert_eq!(before.exposure.observed, Some(ObservedExposure::NotExposed {
        statements: vec!["vex-1".to_string()],
    }));

    let withdrawn_at = now() + Duration::hours(1);
    acceptance.withdraw(withdrawn_at);
    let after = contextual_report(&facts, &inputs(&[acceptance], &evidence, &signals), withdrawn_at + Duration::minutes(1));
    assert_eq!(
        after.exposure.observed, None,
        "what the withdrawn statement declared does not count anymore"
    );
    assert_eq!(after.exposure.state, DimensionState::Unknown);
    let lapsed = after.exposure.statements_lapsed.first().expect("the lapse is listed");
    assert_eq!(lapsed.id, "vex-1");
    assert!(
        lapsed.why.contains("withdrawn at"),
        "the report says the acceptance was withdrawn: {}",
        lapsed.why
    );
    let details: Vec<&str> = after.reasons.iter().map(|r| r.detail.as_str()).collect();
    assert!(
        details
            .iter()
            .any(|d| d.contains("no statement is in force") && d.contains("do not speak for the subject anymore")),
        "the reasons say the lapsed acceptance stopped speaking: {details:?}"
    );

    let mut expired = an_accepted_statement("vex-2", "CVE-2024-0002");
    expired.validity.valid_until = now() - Duration::minutes(1);
    let after_expiry = contextual_report(&facts, &inputs(&[expired], &evidence, &signals), now());
    let lapsed = after_expiry
        .exposure
        .statements_lapsed
        .first()
        .expect("the lapse is listed");
    assert!(
        lapsed.why.contains("validity ended at"),
        "an expired acceptance says its validity ended: {}",
        lapsed.why
    );
    assert_eq!(after_expiry.exposure.observed, None);
}

/// The legacy translation does not move: the same fields, with the
/// block beside them or without it, and the same decision.
#[test]
fn the_legacy_fields_and_the_decision_do_not_move() {
    let facts = established_facts();
    let acceptances = [];
    let evidence = [];
    let signals = SignalTable::new();
    let report = contextual_report(&facts, &inputs(&acceptances, &evidence, &signals), now());

    let legacy = to_trust_facts(&facts);
    let with_context = to_trust_facts_with_context(&facts, report);
    assert_eq!(legacy.critical_known, with_context.critical_known);
    assert_eq!(legacy.critical_reachable, with_context.critical_reachable);
    assert_eq!(legacy.exposure, with_context.exposure);
    assert_eq!(legacy.vex_accepted, with_context.vex_accepted);
    assert_eq!(legacy.established, with_context.established);
    assert_eq!(legacy.risk_version, with_context.risk_version);
    assert!(legacy.contextual.is_none());
    assert!(with_context.contextual.is_some());

    // The same policy over the same legacy fields decides the same.
    let policy = TrustPolicy::new(
        "risk-aware",
        "1.0.0",
        vec![Requirement::denying(
            RequirementKind::NoReachableCriticalVulnerability,
        )],
    );
    let subject = Hrn::from_string("hrn:hodei:artifacts:eu-west-1:acme:Artifact/web-1.0.0").expect("an HRN");
    let record = |id: &str| {
        EvidenceRecord::builder(EvidenceId::new(id), subject.clone())
            .subjects(vec![subject.clone()])
            .evidence_type(EvidenceType::ArtifactIntegrity)
            .source(SourceRef::by_external_id(format!("external-{id}")))
            .content(ContentRef::by_digest(ContentDigest::of_bytes(id.as_bytes())))
            .observed_at(now())
            .recorded_at(now())
            .verification(EvidenceVerification::verified("test"))
            .normalization(Normalization::new("test", "1.0.0"))
            .producer(Producer::new("connector", "pipelinek"))
            .build()
    };
    let evidence = vec![record("ev-integrity"), record("ev-sbom")];
    let capsule = CapsuleAssembler::new().assemble(&subject, &evidence, now());
    let plain = evaluate(
        &hodei_trust_policy::TrustContext::builder(&capsule)
            .with_risk(legacy)
            .build(),
        &policy,
    );
    let separated = evaluate(
        &hodei_trust_policy::TrustContext::builder(&capsule)
            .with_risk(with_context)
            .build(),
        &policy,
    );
    assert_eq!(plain.outcome, separated.outcome);
    assert_eq!(plain.reasons, separated.reasons);
}
