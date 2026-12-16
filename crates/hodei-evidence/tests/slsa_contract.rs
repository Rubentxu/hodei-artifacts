//! The contract of the SLSA ladder: the level is an evaluation over the
//! SLSA v1.2 requirements matrix, never a file check.
//!
//! The ladder reads a real provenance through the real chain and says
//! which level may be asserted and on what each requirement got its
//! verdict. The point is the shape of a "no": the JSON existing buys
//! nothing, a requirement nobody evaluated is a visible gap, never a
//! silent pass, and a level the matrix cannot classify asserts nothing.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use hodei_evidence::domain::standards::attestation::ResolvedDependency;
use hodei_evidence::standards::dsse::VerificationKey;
use hodei_evidence::standards::slsa::{
    PREVIOUS_ASSESSMENT_VERSION, RequirementStatus, SLSA_ASSESSMENT_VERSION, SlsaAssessment,
    SlsaBuildLevel, SlsaExpectations, SlsaFinding, SlsaRequirement, assess_provenance,
};
use hodei_evidence::standards::{ExpectedIdentity, RootRevision, TrustRoots, cosign_verify};

const GOOD: &str = include_str!("fixtures/trust-chain/cosign-good.dsse.json");
const WRONG_DIGEST: &str = include_str!("fixtures/trust-chain/cosign-wrong-digest.dsse.json");
const TRUNCATED: &str = include_str!("fixtures/trust-chain/cosign-truncated.dsse.json");
const BARE: &str = include_str!("fixtures/trust-chain/cosign-bare.dsse.json");
const FOREIGN_ROOT: &str = include_str!("fixtures/trust-chain/cosign-foreign-root.dsse.json");
const ALPHA_POINT: &str = include_str!("fixtures/trust-chain/trust-root-alpha-public-point.hex");

const KEY_ID_ALPHA: &str = "hsp154-root-alpha-v1";
const GOOD_DIGEST: &str = "ac9da485d6eac8c161117ecd4155cf50bdb330c8241234d669aef1edba265a06";
const BUILDER: &str = "https://builders.example/hsp154-builder@v1";
const ISSUER: &str = "registry.example";

fn point(hex: &str) -> Vec<u8> {
    hex.trim()
        .as_bytes()
        .chunks(2)
        .map(|pair| {
            let text = std::str::from_utf8(pair).expect("the hexadecimal is text");
            u8::from_str_radix(text, 16).expect("the hexadecimal is a byte")
        })
        .collect()
}

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("a timestamp")
        .with_timezone(&Utc)
}

fn alpha_roots() -> TrustRoots {
    let mut roots = TrustRoots::new();
    roots.activate(
        RootRevision {
            lineage: "alpha".to_string(),
            revision: 1,
            key: VerificationKey {
                key_id: KEY_ID_ALPHA.to_string(),
                point: point(ALPHA_POINT),
            },
            issuer: Some(ISSUER.to_string()),
            activated_at: at("2026-01-01T00:00:00Z"),
            retired_at: None,
            revoked_at: None,
        },
        "alice",
        "the root the deployment ships",
    );
    roots
}

fn expected(digest: &str) -> ExpectedIdentity {
    ExpectedIdentity {
        subject_algorithm: "sha256".to_string(),
        subject_digest: digest.to_string(),
        issuer: Some(ISSUER.to_string()),
        builder_id: Some(BUILDER.to_string()),
    }
}

/// The expectations of the good case: the builder trusted, the issuer of
/// the hosted platform pinned, and none of the L3 establishments made.
fn expectations() -> SlsaExpectations {
    SlsaExpectations {
        trusted_builder_ids: vec![BUILDER.to_string()],
        pinned_issuer: Some(ISSUER.to_string()),
        builder_identity_proven: false,
        hermetic_declared_complete: false,
        isolated_platform_established: false,
    }
}

fn verify(envelope: &str, digest: &str, identity: &ExpectedIdentity) -> hodei_evidence::standards::ChainVerification {
    cosign_verify(envelope, &alpha_roots(), identity, at("2026-03-04T10:15:00Z"))
        .expect("the chain is read")
}

fn status_of(
    assessment: &SlsaAssessment,
    requirement: SlsaRequirement,
) -> &RequirementStatus {
    &assessment
        .findings
        .iter()
        .find(|finding| finding.requirement == requirement)
        .unwrap_or_else(|| panic!("the ladder always carries {requirement:?}"))
        .status
}

/// A signed, bound, identity-pinned provenance earns L2 -- and stops
/// there while the L3 requirements are gaps: a gap is not a pass. The
/// signature is the L2 requirement now: L1 needed none of it.
#[test]
fn a_verified_provenance_asserts_l2_with_the_l3_gaps_visible() {
    let chain = verify(GOOD, GOOD_DIGEST, &expected(GOOD_DIGEST));
    let assessment = assess_provenance(&chain, &expected(GOOD_DIGEST), &expectations());

    assert_eq!(assessment.asserted_level(), Some(SlsaBuildLevel::L2));
    assert!(assessment.may_assert(SlsaBuildLevel::L1));
    assert!(assessment.may_assert(SlsaBuildLevel::L2));
    assert!(
        !assessment.may_assert(SlsaBuildLevel::L3),
        "the L3 requirements were not evaluated; the level is not asserted"
    );

    // The subject, the builder and the issuer are the verified half of
    // the level profile.
    assert_eq!(
        *status_of(&assessment, SlsaRequirement::SubjectVerified),
        RequirementStatus::Met
    );
    assert_eq!(
        *status_of(&assessment, SlsaRequirement::BuilderTrusted),
        RequirementStatus::Met
    );
    assert_eq!(
        *status_of(&assessment, SlsaRequirement::IssuerPinned),
        RequirementStatus::Met
    );

    // And the gaps name what is missing, instead of going silently green.
    let gaps = assessment.gaps();
    assert_eq!(
        gaps.len(),
        3,
        "unforgeable provenance, the isolated platform and hermetic completeness: {gaps:?}"
    );
    let gap_requirements = gaps
        .iter()
        .map(|gap| gap.requirement)
        .collect::<Vec<_>>();
    assert!(gap_requirements.contains(&SlsaRequirement::NonFalsifiable), "{gap_requirements:?}");
    assert!(gap_requirements.contains(&SlsaRequirement::IsolatedPlatform), "{gap_requirements:?}");
    assert!(gap_requirements.contains(&SlsaRequirement::HermeticBuild), "{gap_requirements:?}");
    assert!(
        gaps.iter()
            .all(|gap| matches!(gap.status, RequirementStatus::NotEvaluated { .. })),
        "a gap is NotEvaluated, never Met and never NotMet: {gaps:?}"
    );
}

/// The subject expectation applies at every level: a provenance whose
/// subject is not the artifact asserts NOTHING -- the signature exists,
/// the binding does not, and there is no level below the floor.
#[test]
fn a_provenance_about_the_wrong_artifact_asserts_nothing() {
    let chain = verify(WRONG_DIGEST, GOOD_DIGEST, &expected(GOOD_DIGEST));
    let assessment = assess_provenance(&chain, &expected(GOOD_DIGEST), &expectations());

    assert_eq!(
        assessment.asserted_level(),
        None,
        "the subject expectation fails the floor of every level"
    );
    assert!(
        !assessment.may_assert(SlsaBuildLevel::L1),
        "a provenance that does not name the artifact may not assert even L1"
    );
    let unmet = assessment.unmet_at(SlsaBuildLevel::L1);
    assert_eq!(unmet.len(), 1, "the one unmet floor requirement: {unmet:?}");
    assert_eq!(unmet[0].requirement, SlsaRequirement::SubjectVerified);
}

/// The builder expectation applies at every level too: a builder outside
/// the trusted list fails the floor, even when the signature and the
/// subject hold.
#[test]
fn an_untrusted_builder_fails_the_floor_of_every_level() {
    let chain = verify(GOOD, GOOD_DIGEST, &expected(GOOD_DIGEST));
    let expectations = SlsaExpectations {
        trusted_builder_ids: vec!["https://builders.example/someone-else@v9".to_string()],
        ..expectations()
    };

    let assessment = assess_provenance(&chain, &expected(GOOD_DIGEST), &expectations);

    assert_eq!(assessment.asserted_level(), None);
    assert!(matches!(
        status_of(&assessment, SlsaRequirement::BuilderTrusted),
        RequirementStatus::NotMet { .. }
    ));
    assert_eq!(
        assessment
            .unmet_at(SlsaBuildLevel::L1)
            .iter()
            .map(|finding| finding.requirement)
            .collect::<Vec<_>>(),
        vec![SlsaRequirement::BuilderTrusted],
    );
}

/// SLSA v1.2 asks no signature and no hosted platform for L1: an
/// unsigned but readable provenance that names the artifact and the
/// trusted builder asserts L1, with the signature requirement visible as
/// the NotMet that stops L2.
#[test]
fn an_unsigned_provenance_asserts_l1_because_v1_2_asks_no_signature() {
    let chain = verify(BARE, GOOD_DIGEST, &expected(GOOD_DIGEST));
    let assessment = assess_provenance(&chain, &expected(GOOD_DIGEST), &expectations());

    assert_eq!(assessment.asserted_level(), Some(SlsaBuildLevel::L1));
    assert!(
        !assessment.may_assert(SlsaBuildLevel::L2),
        "the signature requirement is not met: {assessment:?}"
    );
    assert!(matches!(
        status_of(&assessment, SlsaRequirement::ProvenanceSigned),
        RequirementStatus::NotMet { .. }
    ));
    let l2_refusals = assessment
        .unmet_at(SlsaBuildLevel::L2)
        .iter()
        .map(|finding| finding.requirement)
        .collect::<Vec<_>>();
    assert!(
        l2_refusals.contains(&SlsaRequirement::ProvenanceSigned),
        "the signature is the refusal at L2: {l2_refusals:?}"
    );
}

/// The file existing is not the assessment: a signed bundle whose
/// statement cannot be read asserts nothing, not even L1.
#[test]
fn the_mere_existence_of_a_signed_file_asserts_nothing() {
    let chain = verify(TRUNCATED, GOOD_DIGEST, &expected(GOOD_DIGEST));

    let assessment = assess_provenance(&chain, &expected(GOOD_DIGEST), &expectations());

    assert_eq!(assessment.asserted_level(), None);
    assert!(
        matches!(
            status_of(&assessment, SlsaRequirement::ProvenanceAvailable),
            RequirementStatus::NotMet { .. }
        ),
        "the predicate type is what makes the provenance available, not the file"
    );
    assert!(
        !assessment.may_assert(SlsaBuildLevel::L1),
        "a provenance that cannot be read may not even assert L1"
    );
}

/// An authenticity claim that failed leaves the statement's claims
/// unevaluated: a signature from a key the deployment does not know
/// refuses the floor of every level -- the honest FAILED, never a
/// laundered pass.
#[test]
fn a_refused_authenticity_claim_asserts_nothing() {
    let chain = verify(FOREIGN_ROOT, GOOD_DIGEST, &expected(GOOD_DIGEST));
    let expectations = SlsaExpectations {
        builder_identity_proven: true,
        hermetic_declared_complete: true,
        isolated_platform_established: true,
        ..expectations()
    };

    let assessment = assess_provenance(&chain, &expected(GOOD_DIGEST), &expectations);

    assert_eq!(
        assessment.asserted_level(),
        None,
        "no level over material whose authenticity was refused"
    );
    assert!(matches!(
        status_of(&assessment, SlsaRequirement::SubjectVerified),
        RequirementStatus::NotEvaluated { .. }
    ));
    assert!(matches!(
        status_of(&assessment, SlsaRequirement::BuilderTrusted),
        RequirementStatus::NotEvaluated { .. }
    ));
    assert!(
        !assessment.unmet_at(SlsaBuildLevel::L1).is_empty(),
        "the floor counts the gaps: a refused authenticity claim is a FAILED, not a pass"
    );
}

/// R16-07: complete inputs alone do not satisfy `isolated_platform`.
/// Knowing every declared input (each with a digest, and the deployment
/// establishing that nothing was left undeclared) proves hermetic
/// completeness, not isolation between builds, protection of platform
/// secrets or cache controls. Without a specific isolation evaluation
/// the isolated-platform requirement stays `NotEvaluated` and L3 is not
/// asserted, however complete the inputs are.
#[test]
fn complete_inputs_without_isolation_evaluation_do_not_satisfy_isolated_platform() {
    let mut chain = verify(GOOD, GOOD_DIGEST, &expected(GOOD_DIGEST));
    // A completely declared input set: the one resolved dependency
    // carries its digest, and the deployment establishes that nothing
    // was left undeclared. Completeness is real here -- and still buys
    // nothing toward isolation. (The parsed statement is the
    // evaluator's input fact; the chain already ran over the fixture.)
    chain
        .attestation
        .statement
        .predicate
        .resolved_dependencies
        .push(ResolvedDependency {
            uri: "https://deps.example/lib@v1".to_string(),
            digests: BTreeMap::from([(
                "sha256".to_string(),
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            )]),
        });
    let expectations = SlsaExpectations {
        builder_identity_proven: true,
        hermetic_declared_complete: true,
        ..expectations()
    };

    let assessment = assess_provenance(&chain, &expected(GOOD_DIGEST), &expectations);

    // Hermetic completeness holds on its own finding...
    assert_eq!(
        *status_of(&assessment, SlsaRequirement::HermeticBuild),
        RequirementStatus::Met,
        "every declared input is digested and completeness established"
    );
    // ...but isolated_platform was never specifically evaluated, so it
    // stays a gap that names what is missing, never a pass.
    let isolated = status_of(&assessment, SlsaRequirement::IsolatedPlatform);
    assert!(
        matches!(isolated, RequirementStatus::NotEvaluated { .. }),
        "complete inputs alone must not satisfy isolated_platform: {isolated:?}"
    );
    assert!(
        isolated
            .gap()
            .is_some_and(|gap| gap.contains("isolated_platform")),
        "the gap names the unevaluated requirement: {isolated:?}"
    );
    assert_eq!(
        assessment.asserted_level(),
        Some(SlsaBuildLevel::L2),
        "without isolation evaluated, L3 is never asserted on completeness alone"
    );
    assert!(
        !assessment.may_assert(SlsaBuildLevel::L3),
        "completeness is not isolation: L3 stays unasserted"
    );
}

/// The mirror case: a specifically evaluated isolated platform that is
/// not hermetic meets `isolated_platform` and fails only the hermetic
/// extra. The two directions are distinguished finding by finding --
/// neither property is bought with the other.
#[test]
fn an_isolated_platform_that_is_not_hermetic_is_distinguished_from_complete_inputs() {
    let chain = verify(GOOD, GOOD_DIGEST, &expected(GOOD_DIGEST));
    let isolated = SlsaExpectations {
        builder_identity_proven: true,
        isolated_platform_established: true,
        ..expectations()
    };

    // Isolation established, completeness not established.
    let without_completeness = assess_provenance(&chain, &expected(GOOD_DIGEST), &isolated);
    assert_eq!(
        *status_of(&without_completeness, SlsaRequirement::IsolatedPlatform),
        RequirementStatus::Met,
        "the specific isolation evaluation sustains isolated_platform"
    );
    assert!(
        matches!(
            status_of(&without_completeness, SlsaRequirement::HermeticBuild),
            RequirementStatus::NotEvaluated { .. }
        ),
        "hermetic completeness was not established: {:?}",
        status_of(&without_completeness, SlsaRequirement::HermeticBuild)
    );
    assert_eq!(
        without_completeness.asserted_level(),
        Some(SlsaBuildLevel::L2),
        "Hodei's hermetic extra still gates L3, on its own finding"
    );

    // Isolation established, but a resolved dependency is declared
    // without a digest: isolated_platform still holds, hermeticity is
    // refused with the reason named.
    let mut incomplete_chain = verify(GOOD, GOOD_DIGEST, &expected(GOOD_DIGEST));
    incomplete_chain
        .attestation
        .statement
        .predicate
        .resolved_dependencies
        .push(ResolvedDependency {
            uri: "https://deps.example/undigested@v1".to_string(),
            digests: BTreeMap::new(),
        });
    let with_undigested = assess_provenance(
        &incomplete_chain,
        &expected(GOOD_DIGEST),
        &SlsaExpectations {
            hermetic_declared_complete: true,
            ..isolated.clone()
        },
    );
    assert_eq!(
        *status_of(&with_undigested, SlsaRequirement::IsolatedPlatform),
        RequirementStatus::Met,
        "a digest-less declaration says nothing against platform isolation"
    );
    assert!(
        matches!(
            status_of(&with_undigested, SlsaRequirement::HermeticBuild),
            RequirementStatus::NotMet { .. }
        ),
        "the hermetic finding refuses the undigested declaration: {:?}",
        status_of(&with_undigested, SlsaRequirement::HermeticBuild)
    );
    assert_eq!(with_undigested.asserted_level(), Some(SlsaBuildLevel::L2));
}

/// When the deployment establishes the L3 requirements elsewhere, the
/// ladder says L3: the level follows the evaluation, in both directions.
#[test]
fn a_fully_established_ladder_asserts_l3() {
    let chain = verify(GOOD, GOOD_DIGEST, &expected(GOOD_DIGEST));
    let expectations = SlsaExpectations {
        builder_identity_proven: true,
        hermetic_declared_complete: true,
        isolated_platform_established: true,
        ..expectations()
    };

    let assessment = assess_provenance(&chain, &expected(GOOD_DIGEST), &expectations);

    assert_eq!(assessment.asserted_level(), Some(SlsaBuildLevel::L3));
    assert!(
        assessment.gaps().is_empty(),
        "every requirement was evaluated: {:?}",
        assessment.gaps()
    );
}

/// The platform guarantees -- hosted, unforgeable, isolated -- rest on
/// the evaluation and the configured expectations, never on the
/// signature or the statement's words. A signature that holds and a
/// builder the policy trusts prove nothing of them.
#[test]
fn the_platform_guarantees_rest_on_the_evaluation_not_on_the_signature() {
    let chain = verify(GOOD, GOOD_DIGEST, &expected(GOOD_DIGEST));

    // The signature holds and the builder is trusted; without the
    // establishments the guarantees stay unevaluated.
    let without = assess_provenance(&chain, &expected(GOOD_DIGEST), &expectations());
    assert!(matches!(
        status_of(&without, SlsaRequirement::NonFalsifiable),
        RequirementStatus::NotEvaluated { .. }
    ));
    assert!(matches!(
        status_of(&without, SlsaRequirement::HermeticBuild),
        RequirementStatus::NotEvaluated { .. }
    ));
    assert!(matches!(
        status_of(&without, SlsaRequirement::IsolatedPlatform),
        RequirementStatus::NotEvaluated { .. }
    ));

    // Without a pinned issuer the platform identity is unevaluated even
    // though the signature holds: L2 is not asserted.
    let unpinned = assess_provenance(
        &chain,
        &expected(GOOD_DIGEST),
        &SlsaExpectations {
            pinned_issuer: None,
            ..expectations()
        },
    );
    assert!(matches!(
        status_of(&unpinned, SlsaRequirement::IssuerPinned),
        RequirementStatus::NotEvaluated { .. }
    ));
    assert_eq!(
        unpinned.asserted_level(),
        Some(SlsaBuildLevel::L1),
        "without the platform identity L2 is not assertable"
    );
}

/// The issuer pin and hermetic completeness are Hodei's extras over
/// the standard, and the assessment cites which requirement is the
/// spec's and which is Hodei's own. Isolation is the spec's finding:
/// it carries the exact crate name `isolated_platform`, and
/// hermetic completeness evaluates no SLSA v1.2 requirement at all.
#[test]
fn the_hodei_extras_are_marked_apart_from_the_standard() {
    use SlsaRequirement::{
        BuilderTrusted, HermeticBuild, IsolatedPlatform, IssuerPinned, NonFalsifiable,
        ProvenanceAvailable, ProvenanceSigned, SubjectVerified,
    };

    let extras = [IssuerPinned, HermeticBuild];
    for requirement in [
        ProvenanceAvailable,
        SubjectVerified,
        BuilderTrusted,
        ProvenanceSigned,
        NonFalsifiable,
        IsolatedPlatform,
    ] {
        assert!(
            !requirement.is_hodei_extra(),
            "{requirement:?} evaluates a requirement of the spec"
        );
    }
    for requirement in extras {
        assert!(
            requirement.is_hodei_extra(),
            "{requirement:?} is Hodei's own demand over the standard"
        );
    }

    // The v1.2 requirements each finding evaluates.
    assert_eq!(
        ProvenanceAvailable.slsa_v12_requirement(),
        Some("provenance_exists")
    );
    assert_eq!(
        ProvenanceSigned.slsa_v12_requirement(),
        Some("provenance_authentic")
    );
    assert_eq!(
        IssuerPinned.slsa_v12_requirement(),
        Some("hosted_platform"),
        "the extra is the evaluation of the hosted platform's identity"
    );
    assert_eq!(
        NonFalsifiable.slsa_v12_requirement(),
        Some("provenance_unforgeable")
    );
    assert_eq!(
        IsolatedPlatform.slsa_v12_requirement(),
        Some("isolated_platform"),
        "isolation is the spec requirement, under its exact name"
    );
    assert_eq!(
        HermeticBuild.slsa_v12_requirement(),
        None,
        "hermetic completeness is required at no SLSA v1.2 level: it evaluates no spec requirement"
    );
}

/// The result cites the specification version, the evaluator version and
/// the normative requirements considered -- serialized, so a consumer of
/// a published level reads the citation next to the verdicts.
#[test]
fn the_evaluation_cites_the_spec_the_evaluator_and_the_requirements_considered() {
    let chain = verify(GOOD, GOOD_DIGEST, &expected(GOOD_DIGEST));
    let assessment = assess_provenance(&chain, &expected(GOOD_DIGEST), &expectations());

    let descriptor = assessment.evaluation_descriptor();
    assert_eq!(descriptor.slsa_spec_version, "1.2");
    assert_eq!(descriptor.evaluator_version, SLSA_ASSESSMENT_VERSION);
    assert!(descriptor.evaluator_is_current);
    assert_eq!(
        descriptor.normative_requirements.len(),
        assessment.findings.len(),
        "every finding is cited as a normative requirement"
    );

    let serialized = serde_json::to_value(&descriptor).expect("the descriptor serializes");
    assert_eq!(serialized["slsa_spec_version"], "1.2");
    assert_eq!(serialized["evaluator_version"], SLSA_ASSESSMENT_VERSION);
    let cited = serialized["normative_requirements"]
        .as_array()
        .expect("the requirements are a list");
    let hosted = cited
        .iter()
        .find(|entry| entry["requirement"] == "issuer_pinned")
        .expect("the issuer pin is cited");
    assert_eq!(hosted["slsa_v12_requirement"], "hosted_platform");
    assert_eq!(hosted["is_hodei_extra"], true);
    assert_eq!(hosted["minimum_level"], "L2");

    let isolated = cited
        .iter()
        .find(|entry| entry["requirement"] == "isolated_platform")
        .expect("the isolated platform is cited under its exact name");
    assert_eq!(isolated["slsa_v12_requirement"], "isolated_platform");
    assert_eq!(isolated["is_hodei_extra"], false);
    assert_eq!(isolated["minimum_level"], "L3");

    let hermetic = cited
        .iter()
        .find(|entry| entry["requirement"] == "hermetic_build")
        .expect("hermetic completeness is cited apart from isolation");
    assert_eq!(hermetic["slsa_v12_requirement"], serde_json::Value::Null);
    assert_eq!(hermetic["is_hodei_extra"], true);
    assert_eq!(hermetic["minimum_level"], "L3");
}

/// A requirement that is missing or not evaluated refuses its level: no
/// implicit approval, at any level, for any requirement of the matrix.
#[test]
fn an_incomplete_evaluation_asserts_no_level() {
    let chain = verify(GOOD, GOOD_DIGEST, &expected(GOOD_DIGEST));
    let full = assess_provenance(
        &chain,
        &expected(GOOD_DIGEST),
        &SlsaExpectations {
            builder_identity_proven: true,
            hermetic_declared_complete: true,
            isolated_platform_established: true,
            ..expectations()
        },
    );
    assert_eq!(full.asserted_level(), Some(SlsaBuildLevel::L3));

    // For every requirement of the matrix: turning its verdict into a
    // gap refuses the level it gates and everything above it.
    for finding in &full.findings {
        let requirement = finding.requirement;
        let mut incomplete = full.clone();
        incomplete.findings = full
            .findings
            .iter()
            .map(|other| {
                if other.requirement == requirement {
                    SlsaFinding {
                        requirement,
                        status: RequirementStatus::NotEvaluated {
                            gap: "the mutant left this unevaluated".to_string(),
                        },
                    }
                } else {
                    other.clone()
                }
            })
            .collect();

        let floor = requirement.minimum_level();
        let asserted = incomplete.asserted_level();
        assert!(
            asserted.is_none_or(|level| level < floor),
            "a gap under {requirement:?} must refuse {floor:?}: got {asserted:?}"
        );
        // And the floor of the gated level counts the gap as unmet.
        assert!(
            incomplete
                .unmet_at(floor)
                .iter()
                .any(|unmet| unmet.requirement == requirement),
            "the unmet list of {floor:?} names the gap under {requirement:?}"
        );
    }
}

/// A recorded assessment is conserved with the matrix of its own
/// evaluator version: the previous ladder read the signature at L1 and
/// the subject at L2, and its verdicts are read with THAT ladder --
/// never re-graded in place, never carried over as current.
#[test]
fn a_recorded_legacy_ladder_is_read_with_its_own_matrix() {
    // What an earlier evaluator recorded: the subject was a gap at ITS
    // L2, and its ladder still asserted L1 over the signature alone.
    let recorded: SlsaAssessment = serde_json::from_str(
        r#"{
        "assessor_version": "1.0.0",
        "findings": [
            {"requirement": "provenance_available", "status": "met"},
            {"requirement": "provenance_signed", "status": "met"},
            {"requirement": "subject_verified",
             "status": {"not_evaluated": {"gap": "the statement was not bound then"}}},
            {"requirement": "builder_trusted", "status": "met"},
            {"requirement": "issuer_pinned", "status": "met"},
            {"requirement": "non_falsifiable", "status": "met"},
            {"requirement": "hermetic_build", "status": "met"}
        ]
    }"#,
    )
    .expect("a recorded assessment reads back");

    assert!(recorded.ladder_recognized());
    assert!(!recorded.evaluator_is_current());
    assert_eq!(
        recorded.asserted_level(),
        Some(SlsaBuildLevel::L1),
        "the legacy ladder asks the signature for L1 and the subject for L2"
    );

    // The same findings, produced by the current evaluator: the subject
    // expectation applies at the floor now, so the gap refuses L1.
    let mut current = recorded.clone();
    current.assessor_version = SLSA_ASSESSMENT_VERSION.to_string();
    assert_eq!(
        current.asserted_level(),
        None,
        "the same verdicts classify differently under each matrix"
    );

    // An evaluator version nobody knows can assert nothing: conserved,
    // readable, never a pass.
    let mut unknown = recorded.clone();
    unknown.assessor_version = "9.9.9".to_string();
    assert!(!unknown.ladder_recognized());
    assert_eq!(unknown.asserted_level(), None);
}

/// A 2.0.0 recorded assessment is conserved with the semantics that
/// produced it: there, hermetic completeness was read as
/// `isolated_platform`. It still asserts L3 under its own matrix, it
/// is not current, and its citation keeps that historical reading --
/// issued evidence never changes meaning in place. The same seven
/// findings stamped with the current version assert only L2: the
/// current matrix requires an `isolated_platform` verdict of its own,
/// which a 2.0.0 record never carried.
#[test]
fn a_recorded_2_0_0_assessment_keeps_its_own_isolated_platform_semantics() {
    let recorded: SlsaAssessment = serde_json::from_str(
        r#"{
        "assessor_version": "2.0.0",
        "findings": [
            {"requirement": "provenance_available", "status": "met"},
            {"requirement": "provenance_signed", "status": "met"},
            {"requirement": "subject_verified", "status": "met"},
            {"requirement": "builder_trusted", "status": "met"},
            {"requirement": "issuer_pinned", "status": "met"},
            {"requirement": "non_falsifiable", "status": "met"},
            {"requirement": "hermetic_build", "status": "met"}
        ]
    }"#,
    )
    .expect("a recorded 2.0.0 assessment reads back");

    assert!(recorded.ladder_recognized());
    assert!(
        !recorded.evaluator_is_current(),
        "2.0.0 is conserved, not current: {} is",
        SLSA_ASSESSMENT_VERSION
    );
    assert_eq!(
        recorded.asserted_level(),
        Some(SlsaBuildLevel::L3),
        "under its own 2.0.0 matrix the record asserts what it asserted then"
    );

    let descriptor = recorded.evaluation_descriptor();
    assert_eq!(descriptor.evaluator_version, PREVIOUS_ASSESSMENT_VERSION);
    assert!(!descriptor.evaluator_is_current);
    assert_eq!(
        descriptor.normative_requirements.len(),
        7,
        "the 2.0.0 citation covers its own seven-requirement matrix"
    );
    assert!(
        descriptor
            .normative_requirements
            .iter()
            .all(|entry| entry.requirement != SlsaRequirement::IsolatedPlatform),
        "2.0.0 carried no separate isolation finding: {:?}",
        descriptor.normative_requirements
    );
    let hermetic = descriptor
        .normative_requirements
        .iter()
        .find(|entry| entry.requirement == SlsaRequirement::HermeticBuild)
        .expect("hermetic_build is cited");
    assert_eq!(
        hermetic.slsa_v12_requirement.as_deref(),
        Some("isolated_platform"),
        "historically, hermetic_build carried isolated_platform under 2.0.0"
    );
    assert!(
        !hermetic.is_hodei_extra,
        "and it was the spec finding then, not an extra"
    );
    assert_eq!(hermetic.minimum_level, Some(SlsaBuildLevel::L3));

    // The identical findings under the current version: the absent
    // isolated_platform verdict refuses L3. Nothing was re-graded in
    // place -- the version stamp is what changed the reading.
    let mut current = recorded.clone();
    current.assessor_version = SLSA_ASSESSMENT_VERSION.to_string();
    assert_eq!(current.asserted_level(), Some(SlsaBuildLevel::L2));
    assert_eq!(current.evaluation_descriptor().normative_requirements.len(), 8);
}

/// A pin nobody enforced cannot be reported as satisfied
/// A recorded assessment that carries fewer verdicts than the matrix
/// demands asserts nothing above what it carries whole: the missing
/// requirements are absent -- not passed -- and the unmet list of the
/// level names the absence, with no verdict to show for it.
#[test]
fn a_recorded_assessment_with_missing_findings_never_asserts_the_levels_it_omits() {
    // Five `Met` verdicts: everything of L1 and L2, but neither of the
    // two L3 requirements.
    let recorded: SlsaAssessment = serde_json::from_str(
        r#"{
        "assessor_version": "2.0.0",
        "findings": [
            {"requirement": "provenance_available", "status": "met"},
            {"requirement": "provenance_signed", "status": "met"},
            {"requirement": "subject_verified", "status": "met"},
            {"requirement": "builder_trusted", "status": "met"},
            {"requirement": "issuer_pinned", "status": "met"}
        ]
    }"#,
    )
    .expect("a recorded assessment reads back");

    assert_eq!(
        recorded.asserted_level(),
        Some(SlsaBuildLevel::L2),
        "the two L3 requirements are absent from the findings: L3 is never asserted"
    );

    let unmet = recorded.unmet_at(SlsaBuildLevel::L3);
    assert_eq!(unmet.len(), 2, "the two absent requirements: {unmet:?}");
    assert!(
        unmet.iter().all(|refusal| refusal.verdict.is_none()),
        "an absent requirement carries no verdict: {unmet:?}"
    );
    let absent = unmet
        .iter()
        .map(|refusal| refusal.requirement)
        .collect::<Vec<_>>();
    assert!(absent.contains(&SlsaRequirement::NonFalsifiable), "{absent:?}");
    assert!(absent.contains(&SlsaRequirement::HermeticBuild), "{absent:?}");

    // The citation covers the complete matrix: the absent requirements
    // are cited as `NotEvaluated` with the absence named, never dropped.
    let descriptor = recorded.evaluation_descriptor();
    assert_eq!(
        descriptor.normative_requirements.len(),
        7,
        "the citation names every requirement of the matrix"
    );
    for absent_requirement in [SlsaRequirement::NonFalsifiable, SlsaRequirement::HermeticBuild] {
        let cited = descriptor
            .normative_requirements
            .iter()
            .find(|entry| entry.requirement == absent_requirement)
            .unwrap_or_else(|| panic!("the citation names {absent_requirement:?}"));
        assert_eq!(
            cited.status,
            RequirementStatus::NotEvaluated {
                gap: "the assessment carries no verdict for this requirement".to_string(),
            },
            "the absence is cited, not omitted"
        );
        assert_eq!(cited.minimum_level, Some(SlsaBuildLevel::L3));
    }
}

/// An assessment that carries no findings, or that omits a floor
/// requirement, asserts nothing: the matrix is the canon, and the canon
/// is not satisfied by absence.
#[test]
fn an_assessment_missing_a_floor_requirement_asserts_nothing() {
    let empty: SlsaAssessment =
        serde_json::from_str(r#"{ "assessor_version": "2.0.0", "findings": [] }"#)
            .expect("an empty assessment reads back");
    assert_eq!(
        empty.asserted_level(),
        None,
        "no findings, no levels: absence is not a pass"
    );
    assert_eq!(
        empty.unmet_at(SlsaBuildLevel::L1).len(),
        3,
        "the floor names all three of its absent requirements"
    );

    // Six `Met` verdicts with the floor's provenance missing: the other
    // five cannot stand in for it.
    let without_provenance: SlsaAssessment = serde_json::from_str(
        r#"{
        "assessor_version": "2.0.0",
        "findings": [
            {"requirement": "provenance_signed", "status": "met"},
            {"requirement": "subject_verified", "status": "met"},
            {"requirement": "builder_trusted", "status": "met"},
            {"requirement": "issuer_pinned", "status": "met"},
            {"requirement": "non_falsifiable", "status": "met"},
            {"requirement": "hermetic_build", "status": "met"}
        ]
    }"#,
    )
    .expect("a recorded assessment reads back");
    assert_eq!(without_provenance.asserted_level(), None);
    let floor = without_provenance.unmet_at(SlsaBuildLevel::L1);
    assert_eq!(floor.len(), 1, "{floor:?}");
    assert_eq!(floor[0].requirement, SlsaRequirement::ProvenanceAvailable);
    assert_eq!(floor[0].verdict, None);
}

/// Verdicts the assessment carries twice must agree: a `Met` beside a
/// refusal is a contradiction, and a contradiction refuses the level --
/// duplication never launders a `No`.
#[test]
fn a_contradicted_duplicate_refuses_its_level() {
    let recorded: SlsaAssessment = serde_json::from_str(
        r#"{
        "assessor_version": "2.0.0",
        "findings": [
            {"requirement": "provenance_available", "status": "met"},
            {"requirement": "provenance_signed", "status": "met"},
            {"requirement": "subject_verified", "status": "met"},
            {"requirement": "builder_trusted", "status": "met"},
            {"requirement": "issuer_pinned", "status": "met"},
            {"requirement": "issuer_pinned",
             "status": {"not_met": {"reason": "the pin was never tested"}}},
            {"requirement": "non_falsifiable", "status": "met"},
            {"requirement": "hermetic_build", "status": "met"}
        ]
    }"#,
    )
    .expect("a recorded assessment reads back");

    assert_eq!(
        recorded.asserted_level(),
        Some(SlsaBuildLevel::L1),
        "the contradicted pin refuses L2"
    );
    let unmet = recorded.unmet_at(SlsaBuildLevel::L2);
    assert_eq!(unmet.len(), 1, "the contradicted pin: {unmet:?}");
    assert_eq!(unmet[0].requirement, SlsaRequirement::IssuerPinned);
    assert_eq!(
        unmet[0].verdict,
        Some(RequirementStatus::NotMet {
            reason: "the pin was never tested".to_string(),
        })
    );
}

/// The policy's pin and the chain's pin are two independent inputs. A
/// chain that was pinned to ANOTHER issuer never tested the policy's
/// pin, whatever it decided: the requirement stays unevaluated, and L2
/// is not asserted on a decision about a different issuer.
#[test]
fn a_chain_pinned_to_another_issuer_leaves_the_policy_pin_unevaluated() {
    let elsewhere = ExpectedIdentity {
        issuer: Some("other-registry.example".to_string()),
        ..expected(GOOD_DIGEST)
    };
    let chain =
        cosign_verify(GOOD, &alpha_roots(), &elsewhere, at("2026-03-04T10:15:00Z"))
            .expect("the chain is read");

    let assessment = assess_provenance(&chain, &elsewhere, &expectations());

    let status = status_of(&assessment, SlsaRequirement::IssuerPinned);
    assert!(
        matches!(status, RequirementStatus::NotEvaluated { .. }),
        "a pin the chain never tested is a gap, not a pass: {status:?}"
    );
    assert_eq!(
        assessment.asserted_level(),
        Some(SlsaBuildLevel::L1),
        "L2 needs the policy's own pin to have been tested"
    );
}

/// An issuer the chain never pinned against cannot satisfy the platform
/// requirement: the assessor says `NotEvaluated`, not `Met`, when the
/// question was not put to the chain.
#[test]
fn an_unasked_issuer_pin_is_a_gap_not_a_pass() {
    let chain = verify(GOOD, GOOD_DIGEST, &expected(GOOD_DIGEST));
    // The policy pins an issuer but the chain was run WITHOUT the pin:
    // the verifier never checked it, so the assessor must not claim it.
    let unpinned = ExpectedIdentity {
        issuer: None,
        ..expected(GOOD_DIGEST)
    };

    let assessment = assess_provenance(&chain, &unpinned, &expectations());

    assert!(
        matches!(
            status_of(&assessment, SlsaRequirement::IssuerPinned),
            RequirementStatus::NotEvaluated { .. }
        ),
        "a pin nobody enforced cannot be reported as satisfied"
    );
    assert_eq!(
        assessment.asserted_level(),
        Some(SlsaBuildLevel::L1),
        "without the issuer verdict L2 is not assertable"
    );
}
