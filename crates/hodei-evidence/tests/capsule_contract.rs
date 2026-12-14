//! The contract of the trust capsule and the trust profile.
//!
//! The capsule is the passport of a release: it says, dimension by
//! dimension, which evidence holds the verdict up and which is missing. The
//! M2 UAT is the gate, and these tests are that gate expressed in code.
//!
//! # Guarantees
//!
//! - C1 Every dimension says the identity of its evidence, or says that
//!   there is none. A dimension with no evidence is `MISSING`, and the
//!   absence is a value and not a hole.
//! - C2 The capsule has a content hash and a version, and the same evidence
//!   produces the same capsule. A piece of evidence that arrives later
//!   produces a different capsule and a different hash.
//! - C3 The absent, the stale, the invalid and the contradictory are four
//!   different states, and none of them counts as a good one.
//! - C4 A dimension that could not be established never counts as
//!   established. `MISSING` is not `VERIFIED`.
//! - C5 The evidence that contradicts another claim stays visible: the
//!   capsule does not delete one of them.
//! - C6 The hash covers the inputs and not the moment of the assembly, so
//!   two readers of the same evidence get the same capsule.

use chrono::{DateTime, Duration, TimeZone, Utc};
use hodei_evidence::application::capsule::{CapsuleAssembler, FreshnessThreshold};
use hodei_evidence::domain::capsule::{
    DimensionName, DimensionState, EvidenceLink, TrustCapsule, TrustProfile,
};
use hodei_evidence::domain::evidence::{
    EvidenceId, EvidenceRecord, EvidenceType, EvidenceVerification, Normalization, Producer,
    SourceRef,
};
use hodei_evidence::{ContentDigest, ContentRef};
use kernel::Hrn;

fn subject() -> Hrn {
    Hrn::from_string("hrn:hodei:artifacts:eu-west-1:acme:Artifact/web-1.0.0").expect("an HRN")
}

fn moment(second: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_767_322_800 + second, 0)
        .single()
        .expect("a moment")
}

fn producer() -> Producer {
    Producer::new("connector", "pipelinek").with_version("1.2.3")
}

/// A piece of evidence of a kind, with a verification and a normalizer.
fn evidence(
    id: &str,
    kind: EvidenceType,
    verification: EvidenceVerification,
    normalizer: &str,
    version: &str,
    observed_at: DateTime<Utc>,
) -> EvidenceRecord {
    EvidenceRecord::builder(EvidenceId::new(id), subject())
        .evidence_type(kind)
        .source(SourceRef::by_external_id(format!("external-{id}")))
        .content(ContentRef::by_digest(ContentDigest::of_bytes(
            id.as_bytes(),
        )))
        .observed_at(observed_at)
        .recorded_at(observed_at)
        .verification(verification)
        .normalization(Normalization::new(normalizer, version))
        .producer(producer())
        .build()
}

/// The evidence of a release with everything in place.
fn complete_evidence() -> Vec<EvidenceRecord> {
    let observed = moment(0);
    vec![
        evidence(
            "ev-integrity",
            EvidenceType::ArtifactIntegrity,
            EvidenceVerification::verified("digest"),
            "cyclonedx",
            "1.0.0",
            observed,
        ),
        evidence(
            "ev-sbom",
            EvidenceType::Sbom,
            EvidenceVerification::verified("schema"),
            "cyclonedx",
            "1.0.0",
            observed,
        ),
        evidence(
            "ev-provenance",
            EvidenceType::Provenance,
            EvidenceVerification::verified("dsse"),
            "slsa",
            "1.0.0",
            observed,
        ),
        evidence(
            "ev-signature",
            EvidenceType::SignatureVerification,
            EvidenceVerification::verified("ecdsa-p256"),
            "sigstore",
            "1.0.0",
            observed,
        ),
    ]
}

/// The assembler with a threshold of thirty days.
fn assembler() -> CapsuleAssembler {
    CapsuleAssembler::with_freshness(FreshnessThreshold {
        maximum_age: Duration::days(30),
    })
}

/// C1 Every dimension says its evidence, or says there is none.
#[test]
fn c1_every_dimension_says_which_evidence_holds_it_up() {
    let capsule = assembler().assemble(&subject(), &complete_evidence(), moment(0));

    let integrity = capsule
        .profile
        .dimension(&DimensionName::Integrity)
        .expect("the integrity dimension is there");
    assert_eq!(integrity.state, DimensionState::Verified);
    assert_eq!(integrity.evidence.len(), 1);
    assert_eq!(integrity.evidence[0].evidence_id.as_str(), "ev-integrity");
    assert_eq!(integrity.evidence[0].normalizer, "cyclonedx");
    assert_eq!(integrity.evidence[0].normalizer_version, "1.0.0");
    assert_eq!(
        integrity.evidence[0].verification.status,
        hodei_evidence::domain::evidence::VerificationStatus::Verified
    );

    // The link carries what a reader needs to go and look.
    let link: &EvidenceLink = &integrity.evidence[0];
    assert!(!link.source.external_id.as_deref().unwrap_or("").is_empty());
}

/// C1 A dimension with no evidence says so, and the absence is a value.
#[test]
fn c1_a_dimension_without_evidence_is_missing_and_says_so() {
    let capsule = assembler().assemble(&subject(), &complete_evidence(), moment(0));

    // The assurance of the source is not in the evidence, and the
    // dimension says so instead of being absent. The dimensions that M2
    // covers are always in the profile, with or without evidence: a
    // profile that only shows the dimensions that happen to have evidence
    // cannot answer what is missing.
    let source = capsule
        .profile
        .dimension(&DimensionName::SourceAssurance)
        .expect("the dimension is there");
    assert_eq!(source.state, DimensionState::Missing);
    assert!(
        source.evidence.is_empty(),
        "a missing dimension holds no evidence"
    );
    assert!(
        source.reason.is_some(),
        "a missing dimension says why it is missing"
    );
}

/// C2 The capsule has a hash and a version, and the same evidence gives the
/// same capsule.
#[test]
fn c2_the_same_evidence_gives_the_same_capsule() {
    let records = complete_evidence();
    let first = assembler().assemble(&subject(), &records, moment(0));
    let second = assembler().assemble(&subject(), &records, moment(0));

    assert_eq!(first.content_hash, second.content_hash);
    assert_eq!(first.profile, second.profile);
    assert!(!first.version.is_empty());
}

/// C2 A piece of evidence that arrives later gives a different capsule.
///
/// The hash identifies the inputs, so a capsule under a hash still says what
/// it said when a decision pointed at it.
#[test]
fn c2_a_new_piece_of_evidence_gives_a_new_capsule() {
    let records = complete_evidence();
    let before = assembler().assemble(&subject(), &records, moment(0));

    let mut later = records.clone();
    later.push(evidence(
        "ev-test",
        EvidenceType::TestResult,
        EvidenceVerification::verified("runner"),
        "pipelinek",
        "1.0.0",
        moment(0),
    ));
    let after = assembler().assemble(&subject(), &later, moment(0));

    assert_ne!(
        before.content_hash, after.content_hash,
        "the capsule under the old hash still means the old thing"
    );
    assert_eq!(
        after
            .profile
            .dimension(&DimensionName::TestEvidence)
            .expect("the dimension is there")
            .state,
        DimensionState::Verified
    );
}

/// C6 The hash covers the inputs and not the moment of the assembly.
#[test]
fn c6_the_hash_covers_the_inputs_and_not_the_moment() {
    let records = complete_evidence();
    let early = assembler().assemble(&subject(), &records, moment(0));
    let late = assembler().assemble(&subject(), &records, moment(3600));

    assert_eq!(
        early.content_hash, late.content_hash,
        "two readers of the same evidence get the same capsule"
    );
    assert_ne!(
        early.assembled_at, late.assembled_at,
        "but they know when each one was assembled"
    );
}

/// C3 The absent, the stale, the invalid and the contradictory are four
/// different states.
#[test]
fn c3_the_four_states_of_no_evidence_are_different() {
    let observed = moment(0);
    let now = moment(60 * 60 * 24 * 60); // sixty days later

    // Absent.
    let absent = assembler().assemble(&subject(), &[], now);
    assert_eq!(
        absent
            .profile
            .dimension(&DimensionName::Integrity)
            .expect("the dimension is there")
            .state,
        DimensionState::Missing
    );

    // Stale: the evidence is there but it is old.
    let stale = assembler().assemble(
        &subject(),
        &[evidence(
            "ev-integrity",
            EvidenceType::ArtifactIntegrity,
            EvidenceVerification::verified("digest"),
            "cyclonedx",
            "1.0.0",
            observed,
        )],
        now,
    );
    assert_eq!(
        stale
            .profile
            .dimension(&DimensionName::Integrity)
            .expect("the dimension is there")
            .state,
        DimensionState::Stale
    );
    assert_eq!(
        stale
            .profile
            .dimension(&DimensionName::Integrity)
            .expect("the dimension is there")
            .evidence
            .len(),
        1,
        "the historical reading stays visible"
    );

    // Invalid: the evidence is there and it was checked and it does not
    // hold.
    let invalid = assembler().assemble(
        &subject(),
        &[evidence(
            "ev-integrity",
            EvidenceType::ArtifactIntegrity,
            EvidenceVerification::invalid("digest"),
            "cyclonedx",
            "1.0.0",
            observed,
        )],
        now,
    );
    assert_eq!(
        invalid
            .profile
            .dimension(&DimensionName::Integrity)
            .expect("the dimension is there")
            .state,
        DimensionState::Invalid
    );

    // Mixed verification outcomes do not establish a content contradiction.
    let contradictory = assembler().assemble(
        &subject(),
        &[
            evidence(
                "ev-a",
                EvidenceType::ArtifactIntegrity,
                EvidenceVerification::verified("digest"),
                "cyclonedx",
                "1.0.0",
                observed,
            ),
            evidence(
                "ev-b",
                EvidenceType::ArtifactIntegrity,
                EvidenceVerification::invalid("digest"),
                "other",
                "1.0.0",
                observed,
            ),
        ],
        now,
    );
    assert_eq!(
        contradictory
            .profile
            .dimension(&DimensionName::Integrity)
            .expect("the dimension is there")
            .state,
        DimensionState::Unknown
    );
}

/// C3 The four states are not the same state.
#[test]
fn c3_the_states_are_distinguishable_from_each_other() {
    let states = [
        DimensionState::Missing,
        DimensionState::Stale,
        DimensionState::Invalid,
        DimensionState::Contradictory,
        DimensionState::Unknown,
    ];
    for (index, left) in states.iter().enumerate() {
        for right in states.iter().skip(index + 1) {
            assert_ne!(left, right, "{left} and {right} are different states");
        }
    }
}

/// C4 A dimension that could not be established never counts as
/// established.
#[test]
fn c4_a_dimension_that_cannot_be_established_does_not_count_as_established() {
    let observed = moment(0);
    let now = moment(0);

    // The evidence is there but nobody checked it.
    let unverified = assembler().assemble(
        &subject(),
        &[evidence(
            "ev-integrity",
            EvidenceType::ArtifactIntegrity,
            EvidenceVerification::unverified(),
            "cyclonedx",
            "1.0.0",
            observed,
        )],
        now,
    );
    let dimension = unverified
        .profile
        .dimension(&DimensionName::Integrity)
        .expect("the dimension is there");
    assert_eq!(dimension.state, DimensionState::Unverified);
    assert!(!dimension.is_satisfied());

    // And the profile says which dimensions do not hold up.
    assert!(
        !unverified.profile.unsatisfied().is_empty(),
        "the profile says what is not established"
    );
}

/// C4 The profile never affirms a dimension it has no evidence for.
#[test]
fn c4_the_profile_never_affirms_a_dimension_without_evidence() {
    let capsule = assembler().assemble(&subject(), &complete_evidence(), moment(0));

    for dimension in capsule.profile.dimensions.iter() {
        match dimension.state {
            DimensionState::Verified | DimensionState::Complete => {
                assert!(
                    !dimension.evidence.is_empty(),
                    "{} is affirmed and it has no evidence",
                    dimension.name
                );
            }
            DimensionState::Missing | DimensionState::NotApplicable => {
                assert!(
                    dimension.evidence.is_empty(),
                    "{} has no evidence and it holds some",
                    dimension.name
                );
            }
            _ => {}
        }
    }
}

/// C5 The evidence that contradicts another claim stays visible.
#[test]
fn c5_the_contradicting_claims_stay_visible() {
    let observed = moment(0);
    let capsule = assembler().assemble(
        &subject(),
        &[
            evidence(
                "ev-a",
                EvidenceType::ArtifactIntegrity,
                EvidenceVerification::verified("digest"),
                "cyclonedx",
                "1.0.0",
                observed,
            ),
            evidence(
                "ev-b",
                EvidenceType::ArtifactIntegrity,
                EvidenceVerification::invalid("digest"),
                "other",
                "1.0.0",
                observed,
            ),
        ],
        moment(0),
    );

    let dimension = capsule
        .profile
        .dimension(&DimensionName::Integrity)
        .expect("the dimension is there");
    assert_eq!(dimension.state, DimensionState::Unknown);
    assert!(
        dimension
            .reason
            .as_deref()
            .unwrap()
            .contains("content contradiction has not been evaluated")
    );
    assert_eq!(
        dimension.evidence.len(),
        2,
        "both claims stay visible: the capsule does not delete one of them"
    );
}

/// The profile of a subject with nothing is a profile with dimensions that
/// are all missing, and not an empty profile.
#[test]
fn a_profile_without_evidence_says_so_dimension_by_dimension() {
    let capsule = assembler().assemble(&subject(), &[], moment(0));

    assert!(
        !capsule.profile.dimensions.is_empty(),
        "the profile has the dimensions, even with no evidence"
    );
    for dimension in &capsule.profile.dimensions {
        assert_ne!(dimension.state, DimensionState::Verified);
        assert!(!dimension.is_satisfied());
    }
}

#[test]
fn verified_inventory_does_not_imply_complete_coverage() {
    let capsule = assembler().assemble(&subject(), &complete_evidence(), moment(0));
    let inventory = capsule
        .profile
        .dimension(&DimensionName::InventoryCompleteness)
        .unwrap();
    assert_eq!(inventory.state, DimensionState::Unknown);
    assert_eq!(
        inventory.evidence[0].verification.status,
        hodei_evidence::domain::evidence::VerificationStatus::Verified
    );
    assert!(inventory.reason.is_some());
    let json = serde_json::to_value(&capsule).unwrap();
    assert_eq!(json["version"], "2.0.0");
    assert_eq!(
        serde_json::from_value::<TrustCapsule>(json).unwrap(),
        capsule
    );
}

#[test]
fn capsule_uncertainty_verified_inventory_without_coverage_is_unknown() {
    let record = evidence(
        "sbom",
        EvidenceType::Sbom,
        EvidenceVerification::verified("schema"),
        "cyclonedx",
        "2.0.0",
        moment(0),
    );
    let capsule = assembler().assemble(&subject(), std::slice::from_ref(&record), moment(0));
    let inventory = capsule
        .profile
        .dimension(&DimensionName::InventoryCompleteness)
        .unwrap();
    assert_eq!(inventory.state, DimensionState::Unknown);
    assert!(!inventory.is_satisfied());
    assert_eq!(inventory.evidence, vec![EvidenceLink::of(&record)]);
    assert!(
        inventory
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("coverage"))
    );
}

#[test]
fn verified_partial_inventory_reports_its_declared_scope() {
    use hodei_evidence::domain::evidence::InventoryScope;
    use hodei_evidence::standards::inventory::{read_cyclonedx_17, read_cyclonedx_compositions};
    let document = r#"{"bomFormat":"CycloneDX","specVersion":"1.7","metadata":{"component":{"bom-ref":"root","name":"root"}},"compositions":[{"aggregate":"incomplete","assemblies":["root"]},{"aggregate":"complete","dependencies":["root"]}]}"#;
    let inventory = read_cyclonedx_17(document).unwrap();
    let scope = InventoryScope {
        subject_reference: inventory.subject.unwrap().reference,
        compositions: read_cyclonedx_compositions(document).unwrap(),
    };
    let record = EvidenceRecord::builder(EvidenceId::new("partial"), subject())
        .evidence_type(EvidenceType::Sbom)
        .content(ContentRef::by_digest(inventory.source_digest))
        .verification(EvidenceVerification::verified("signature"))
        .inventory_scope(scope)
        .observed_at(moment(0))
        .recorded_at(moment(0))
        .build();
    let capsule = assembler().assemble(&subject(), &[record], moment(0));
    let dimension = capsule
        .profile
        .dimension(&DimensionName::InventoryCompleteness)
        .unwrap();
    assert_eq!(dimension.state, DimensionState::Partial);
    assert_eq!(
        dimension.evidence[0].verification.status,
        hodei_evidence::domain::evidence::VerificationStatus::Verified
    );
    assert_eq!(
        dimension.evidence[0]
            .inventory_scope
            .as_ref()
            .unwrap()
            .compositions[1]
            .dependencies,
        ["root"]
    );
    assert!(dimension.reason.as_ref().unwrap().contains("structural"));
    let encoded = serde_json::to_string(&capsule).unwrap();
    assert_eq!(
        serde_json::from_str::<TrustCapsule>(&encoded).unwrap(),
        capsule
    );
}

#[test]
fn legacy_evidence_json_keeps_unknown_coverage() {
    let original = complete_evidence()
        .into_iter()
        .find(|r| r.evidence_type() == &EvidenceType::Sbom)
        .unwrap();
    let json = serde_json::to_value(&original).unwrap();
    assert!(json.get("inventory_scope").is_none());
    let restored: EvidenceRecord = serde_json::from_value(json).unwrap();
    assert_eq!(restored, original);
    assert_eq!(restored.inventory_scope(), None);
    let capsule = assembler().assemble(&subject(), &[restored], moment(0));
    assert_eq!(
        capsule
            .profile
            .dimension(&DimensionName::InventoryCompleteness)
            .unwrap()
            .state,
        DimensionState::Unknown
    );
}

#[test]
fn a_different_unscoped_inventory_is_not_reinterpreted_as_the_partial_reading() {
    use hodei_evidence::domain::evidence::InventoryScope;
    use hodei_evidence::domain::standards::sbom::InventoryComposition;
    let scoped = EvidenceRecord::builder(EvidenceId::new("scoped"), subject())
        .subjects(vec![subject()])
        .evidence_type(EvidenceType::Sbom)
        .content(ContentRef::by_digest(ContentDigest::of_bytes(b"first")))
        .inventory_scope(InventoryScope {
            subject_reference: "root".into(),
            compositions: vec![InventoryComposition {
                aggregate: "incomplete".into(),
                assemblies: vec!["root".into()],
                dependencies: vec![],
            }],
        })
        .observed_at(moment(0))
        .recorded_at(moment(0))
        .build();
    let unknown = EvidenceRecord::builder(EvidenceId::new("unrelated"), subject())
        .subjects(vec![subject()])
        .evidence_type(EvidenceType::Sbom)
        .content(ContentRef::by_digest(ContentDigest::of_bytes(b"other")))
        .observed_at(moment(0))
        .recorded_at(moment(0))
        .build();
    let capsule = assembler().assemble(&subject(), &[scoped, unknown], moment(0));
    assert_eq!(
        capsule
            .profile
            .dimension(&DimensionName::InventoryCompleteness)
            .unwrap()
            .state,
        DimensionState::Unknown
    );
}

#[test]
fn capsule_uncertainty_mixed_verification_is_not_a_content_contradiction() {
    for kind in [EvidenceType::Sbom, EvidenceType::ArtifactIntegrity] {
        let records = vec![
            evidence(
                "verified",
                kind.clone(),
                EvidenceVerification::verified("schema"),
                "cyclonedx",
                "2.0.0",
                moment(0),
            ),
            evidence(
                "invalid",
                kind,
                EvidenceVerification::invalid("schema"),
                "other",
                "1.0.0",
                moment(0),
            ),
        ];
        let capsule = assembler().assemble(&subject(), &records, moment(0));
        let name = hodei_evidence::application::capsule::dimension_of(&records[0]);
        let dimension = capsule.profile.dimension(&name).unwrap();
        assert_eq!(dimension.state, DimensionState::Unknown);
        let mut links = records.iter().map(EvidenceLink::of).collect::<Vec<_>>();
        links.sort_by(|left, right| left.evidence_id.cmp(&right.evidence_id));
        assert_eq!(dimension.evidence, links);
        let reason = dimension.reason.as_deref().unwrap();
        assert!(reason.contains("verification") && reason.contains("content"));
        assert!(!dimension.is_satisfied());
    }
}

#[test]
fn capsule_uncertainty_coverage_is_independent_of_verification_and_freshness() {
    let missing = assembler().assemble(&subject(), &[], moment(0));
    assert_eq!(
        missing
            .profile
            .dimension(&DimensionName::InventoryCompleteness)
            .unwrap()
            .state,
        DimensionState::Missing
    );
    for verification in [
        EvidenceVerification::verified("schema"),
        EvidenceVerification::unverified(),
        EvidenceVerification::invalid("schema"),
    ] {
        let record = evidence(
            "sbom",
            EvidenceType::Sbom,
            verification,
            "cyclonedx",
            "1.0.0",
            moment(0),
        );
        for (now, freshness) in [
            (moment(0), DimensionState::Fresh),
            (moment(60 * 24 * 60 * 60), DimensionState::Stale),
        ] {
            let capsule = assembler().assemble(&subject(), std::slice::from_ref(&record), now);
            let inventory = capsule
                .profile
                .dimension(&DimensionName::InventoryCompleteness)
                .unwrap();
            assert_eq!(inventory.state, DimensionState::Unknown);
            assert_eq!(inventory.evidence, vec![EvidenceLink::of(&record)]);
            assert_eq!(
                capsule
                    .profile
                    .dimension(&DimensionName::EvidenceFreshness)
                    .unwrap()
                    .state,
                freshness
            );
        }
    }
}

#[test]
fn capsule_uncertainty_preserves_verified_integrity_and_deterministic_links() {
    let records = vec![
        evidence(
            "sbom-verified",
            EvidenceType::Sbom,
            EvidenceVerification::verified("schema"),
            "cyclonedx",
            "2.0.0",
            moment(0),
        ),
        evidence(
            "sbom-invalid",
            EvidenceType::Sbom,
            EvidenceVerification::invalid("schema"),
            "other",
            "1.0.0",
            moment(0),
        ),
        evidence(
            "integrity",
            EvidenceType::ArtifactIntegrity,
            EvidenceVerification::verified("digest"),
            "digest",
            "1.0.0",
            moment(0),
        ),
    ];
    let first = assembler().assemble(&subject(), &records, moment(0));
    let mut reversed = records.clone();
    reversed.reverse();
    let second = assembler().assemble(&subject(), &reversed, moment(3600));
    assert_eq!(first.profile, second.profile);
    assert_eq!(first.content_hash, second.content_hash);
    assert_eq!(
        first
            .profile
            .dimension(&DimensionName::Integrity)
            .unwrap()
            .state,
        DimensionState::Verified
    );
    let inventory = first
        .profile
        .dimension(&DimensionName::InventoryCompleteness)
        .unwrap();
    assert_eq!(inventory.state, DimensionState::Unknown);
    assert_eq!(inventory.evidence.len(), 2);
    assert_eq!(inventory.evidence[0], EvidenceLink::of(&records[1]));
    assert_eq!(inventory.evidence[1], EvidenceLink::of(&records[0]));
}

#[test]
fn capsule_uncertainty_versions_the_hash_and_keeps_legacy_json_readable() {
    let capsule = assembler().assemble(&subject(), &[], moment(0));
    assert_eq!(capsule.version, "2.0.0");
    assert_eq!(
        capsule.content_hash,
        ContentDigest::sha256("e2b2d23ed493819212222cfdd702e99511bdd7750268841df0ab03b8d699a248")
    );
    // These are the version-one empty-profile hash inputs, not a new reading.
    let legacy_hash =
        ContentDigest::sha256("95de3f51460064f1812ad3e0040595afe08d8b0b2d280afedbce7f3556f9ed9b");
    let mut legacy_json = serde_json::to_value(&capsule).unwrap();
    legacy_json["version"] = serde_json::json!("1.0.0");
    legacy_json["content_hash"] = serde_json::to_value(&legacy_hash).unwrap();
    let legacy: TrustCapsule = serde_json::from_value(legacy_json.clone()).unwrap();
    assert_eq!(legacy.version, "1.0.0");
    assert_eq!(legacy.content_hash, legacy_hash);
    assert_ne!(legacy.content_hash, capsule.content_hash);
    assert_eq!(serde_json::to_value(&legacy).unwrap(), legacy_json);
    for state in [
        DimensionState::Verified,
        DimensionState::Unverified,
        DimensionState::Invalid,
        DimensionState::Contradictory,
        DimensionState::Stale,
        DimensionState::Fresh,
        DimensionState::Missing,
        DimensionState::Unknown,
        DimensionState::Complete,
        DimensionState::Partial,
        DimensionState::NotApplicable,
    ] {
        let restored: DimensionState =
            serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
        assert_eq!(restored, state);
    }
}

/// The capsule is a value that can be sent and received whole.
#[test]
fn the_capsule_travels_whole() {
    let capsule = assembler().assemble(&subject(), &complete_evidence(), moment(0));

    let json = serde_json::to_string(&capsule).expect("the capsule is written");
    let read: TrustCapsule = serde_json::from_str(&json).expect("the capsule is read");
    assert_eq!(read, capsule);

    let profile_json = serde_json::to_string(&capsule.profile).expect("the profile is written");
    let read_profile: TrustProfile =
        serde_json::from_str(&profile_json).expect("the profile is read");
    assert_eq!(read_profile, capsule.profile);
}
