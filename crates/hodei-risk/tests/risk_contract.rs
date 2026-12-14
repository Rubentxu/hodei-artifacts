//! The contract of the risk graph.
//!
//! Seven things are promised and seven things are checked:
//!
//! - The vulnerability ingestion is compatible with OSV and the fixtures
//!   are versioned in the repository.
//! - The matching of versions and ranges resolves the exact version, the
//!   range and the unknown version.
//! - The AFFECTED_BY relation is traversed, and a transitive dependency is
//!   told apart from a direct one.
//! - The VEX ingestion changes the state of the finding per what it
//!   declares, and an unverified VEX does not silence a finding.
//! - The security case opens with its state, and the verified remediation
//!   closes it.
//! - An artefact without an inventory has an unknown state, never
//!   "unaffected".
//! - The package of an advisory and the component of an inventory are
//!   equated by the rule of the PURL, without the version: the ranges of
//!   the advisory say whether the version is affected, a PURL that cannot
//!   be read matches nothing, and nothing is matched by similarity.

use hodei_evidence::domain::graph::RelationType;
use hodei_evidence::domain::standards::sbom::{ComponentKind, Sbom, SbomComponent, SbomFormat};
use hodei_risk::ingestion::matches_package;
use hodei_risk::{
    AffectedState, BlastRadius, CaseState, DependencyKind, Edge, InventoryComponent, Match,
    OsvAffected, SecurityCase, VerificationCriteria, VexStatus, affected_paths, apply_vex,
    blast_radius, component_hrn, ingest, match_version, project, read_osv, read_vex,
    state_without_vex, vulnerability_hrn,
};
use kernel::Hrn;
use serde_json::json;

const ADVISORY: &str = include_str!("fixtures/osv-advisory.json");
const ADVISORY_UNKNOWN: &str = include_str!("fixtures/osv-advisory-unknown-version.json");
const VEX_NOT_AFFECTED: &str = include_str!("fixtures/vex-not-affected.json");
const VEX_UNVERIFIED_FIXED: &str = include_str!("fixtures/vex-unverified-fixed.json");

fn hrn(text: &str) -> Hrn {
    Hrn::from_string(text).expect("an HRN")
}

/// The affected package of the advisory.
fn affected_of(document: &str) -> OsvAffected {
    let advisory = read_osv(document).expect("the document is read");
    advisory.affected.into_iter().next().expect("it has one")
}

// ───────────────────────────── AC1 ─────────────────────────────

/// The vulnerability ingestion is compatible with OSV and the fixtures
/// are versioned in the repository.
#[test]
fn the_ingestion_is_compatible_with_osv() {
    let advisory = read_osv(ADVISORY).expect("the fixture is read");
    assert_eq!(advisory.id, "GHSA-hodei-test-0001");
    assert_eq!(advisory.cve(), Some("CVE-2024-99999"));
    assert_eq!(advisory.affected.len(), 1);
    assert_eq!(advisory.affected[0].package.ecosystem, "Maven");
    assert_eq!(advisory.affected[0].package.name, "org.example:lib-b");
    assert_eq!(
        advisory.affected[0].package.purl.as_deref(),
        Some("pkg:maven/org.example/lib-b@2.0.0")
    );
    assert_eq!(advisory.affected[0].fixed_version(), Some("2.0.1"));
    assert!(!advisory.is_withdrawn());

    // And the fixture is in the repository, versioned with the code.
    assert!(ADVISORY.contains("GHSA-hodei-test-0001"));
}

// ───────────────────────────── AC2 ─────────────────────────────

/// The matching of versions and ranges resolves the exact version, the
/// range and the unknown version.
#[test]
fn the_matching_resolves_the_exact_version_the_range_and_the_unknown_one() {
    let affected = affected_of(ADVISORY);

    // The exact version.
    assert_eq!(match_version(&affected, "2.0.0"), Match::Affected);
    assert_eq!(match_version(&affected, "1.0.0"), Match::Affected);

    // The range: the fixed version is no longer affected.
    assert_eq!(match_version(&affected, "2.0.1"), Match::Unaffected);
    assert_eq!(match_version(&affected, "3.0.0"), Match::Unaffected);

    // And the unknown version: it is NOT "unaffected".
    assert_eq!(
        match_version(&affected, "2024.05.01-SNAPSHOT"),
        Match::Unknown,
        "a version that nobody can order is not a version nobody is affected by"
    );

    // The range that ends at last_affected.
    let affected = affected_of(ADVISORY_UNKNOWN);
    assert_eq!(match_version(&affected, "3.0.9"), Match::Affected);
    assert_eq!(match_version(&affected, "3.1.0"), Match::Unaffected);
}

// ───────────────────────────── AC3 ─────────────────────────────

/// The AFFECTED_BY relation is traversed, and a transitive dependency is
/// told apart from a direct one.
#[test]
fn the_affected_by_relation_is_traversed_and_the_depth_is_told() {
    let graph = vec![
        Edge {
            from: hrn("hrn:hodei:artifacts:eu-west-1:acme:Artifact/app-a"),
            to: hrn("hrn:hodei:artifacts:eu-west-1:acme:Component/p1"),
            relation: RelationType::Contains,
        },
        Edge {
            from: hrn("hrn:hodei:artifacts:eu-west-1:acme:Component/p1"),
            to: hrn("hrn:hodei:artifacts:eu-west-1:acme:Component/p2"),
            relation: RelationType::DependsOn,
        },
        Edge {
            from: hrn("hrn:hodei:artifacts:eu-west-1:acme:Component/p2"),
            to: hrn("hrn:hodei:artifacts:eu-west-1:acme:Vulnerability/v"),
            relation: RelationType::AffectedBy,
        },
        Edge {
            from: hrn("hrn:hodei:artifacts:eu-west-1:acme:Artifact/app-a"),
            to: hrn("hrn:hodei:artifacts:eu-west-1:acme:Deployment/production"),
            relation: RelationType::DeployedAs,
        },
        Edge {
            from: hrn("hrn:hodei:artifacts:eu-west-1:acme:Artifact/app-a"),
            to: hrn("hrn:hodei:artifacts:eu-west-1:acme:Deployment/staging"),
            relation: RelationType::DeployedAs,
        },
        Edge {
            from: hrn("hrn:hodei:artifacts:eu-west-1:acme:Artifact/app-b"),
            to: hrn("hrn:hodei:artifacts:eu-west-1:acme:Component/p3"),
            relation: RelationType::Contains,
        },
    ];

    let vulnerability = hrn("hrn:hodei:artifacts:eu-west-1:acme:Vulnerability/v");
    let paths = affected_paths(&graph, &vulnerability);

    assert_eq!(paths.len(), 1, "A is affected and B is not");
    let path = &paths[0];
    assert_eq!(
        path.artifact,
        hrn("hrn:hodei:artifacts:eu-west-1:acme:Artifact/app-a")
    );
    assert_eq!(
        path.component,
        hrn("hrn:hodei:artifacts:eu-west-1:acme:Component/p2")
    );
    assert_eq!(path.depth, 2, "the dependency is transitive");
    assert!(path.is_transitive());
    assert!(!path.is_direct());
    assert_eq!(path.deployments.len(), 2, "and it runs in two environments");

    // And a direct dependency is one step.
    let mut graph = graph.clone();
    graph.push(Edge {
        from: hrn("hrn:hodei:artifacts:eu-west-1:acme:Artifact/app-c"),
        to: hrn("hrn:hodei:artifacts:eu-west-1:acme:Component/p2"),
        relation: RelationType::Contains,
    });
    let paths = affected_paths(&graph, &vulnerability);
    let direct = paths
        .iter()
        .find(|path| path.artifact == hrn("hrn:hodei:artifacts:eu-west-1:acme:Artifact/app-c"))
        .expect("the direct one is there");
    assert_eq!(direct.depth, 1);
    assert!(direct.is_direct());

    // And the blast radius names what is affected.
    let radius = blast_radius(&graph, &vulnerability);
    assert_eq!(radius.affected_subjects.len(), 2);
    assert_eq!(radius.affected_components.len(), 1);
    assert_eq!(radius.affected_deployments.len(), 2);
}

// ───────────────────────────── AC4 ─────────────────────────────

/// The VEX ingestion changes the state of the finding per what it declares, and
/// an unverified VEX does not silence a finding.
#[test]
fn the_vex_changes_the_state_and_an_unverified_one_does_not_silence_it() {
    // The declaration that says it does not affect.
    let statement = read_vex(VEX_NOT_AFFECTED, "CVE-2024-99999").expect("the fixture is read");
    assert_eq!(statement.status, VexStatus::NotAffected);
    assert!(
        statement
            .products
            .iter()
            .any(|product| product.contains("lib-b"))
    );

    let mut finding = state_without_vex(
        "GHSA-hodei-test-0001",
        "org.example:lib-b",
        Some("2.0.0"),
        true,
        Match::Affected,
        DependencyKind::Transitive,
    );
    assert_eq!(finding.state, AffectedState::Affected);

    // With the verified declaration, the finding is no longer affected and
    // the declaration stays alongside.
    let mut verified = statement.clone();
    verified.verified = true;
    apply_vex(&mut finding, &verified);
    assert_eq!(finding.state, AffectedState::Unaffected);
    let reference = finding.vex.clone().expect("the reference is there");
    assert_eq!(reference.id, statement.id);
    assert!(reference.verified);

    // And with a declaration that is NOT verified, the finding is still
    // there: a declaration that nobody checked is a declaration that
    // someone wrote.
    let mut finding = state_without_vex(
        "GHSA-hodei-test-0001",
        "org.example:lib-b",
        Some("2.0.0"),
        true,
        Match::Affected,
        DependencyKind::Transitive,
    );
    let unverified = read_vex(VEX_UNVERIFIED_FIXED, "CVE-2024-99999").expect("the fixture is read");
    assert_eq!(unverified.status, VexStatus::Fixed);
    assert!(!unverified.is_verified());

    apply_vex(&mut finding, &unverified);
    assert_eq!(
        finding.state,
        AffectedState::Affected,
        "an unverified claim that something is fixed does not silence a finding"
    );
    assert!(
        finding.vex.is_none(),
        "and it is not recorded as having moved it"
    );
}

// ───────────────────────────── AC5 ─────────────────────────────

/// The security case opens with its state, and the verified
/// remediation closes it.
#[test]
fn the_security_case_opens_with_its_state_and_the_verified_remediation_closes_it() {
    let now = chrono::Utc::now();
    let finding = state_without_vex(
        "GHSA-hodei-test-0001",
        "org.example:lib-b",
        Some("2.0.0"),
        true,
        Match::Affected,
        DependencyKind::Transitive,
    );

    let mut case = SecurityCase::open(
        SecurityCase::id_for("GHSA-hodei-test-0001"),
        "GHSA-hodei-test-0001",
        vec![finding.clone()],
        BlastRadius {
            affected_subjects: vec![
                "hrn:hodei:artifacts:eu-west-1:acme:Artifact/app-a".to_string(),
            ],
            depths: Vec::new(),
            affected_deployments: vec!["production".to_string()],
            affected_components: vec!["org.example:lib-b".to_string()],
        },
        VerificationCriteria::new(Some("sha256:fixed".to_string()))
            .with_deployments_removed(vec!["production".to_string()]),
        now,
    );

    assert_eq!(case.state, CaseState::Open);
    assert_eq!(case.trigger, "GHSA-hodei-test-0001");
    assert_eq!(case.findings.len(), 1);

    // And the verified remediation closes it.
    let state = case.verify_remediation("sha256:fixed", &["production".to_string()], now);
    assert_eq!(state, CaseState::VerifiedFixed);
    assert!(case.state.is_closed());
    assert!(
        case.timeline
            .iter()
            .any(|event| matches!(event.kind, hodei_risk::CaseEventKind::Verified)),
        "and the verification is in the timeline"
    );
}

// ───────────────────────────── AC6 ─────────────────────────────

/// An artifact without an SBOM has an unknown state, not "unaffected".
#[test]
fn an_artifact_without_an_inventory_has_an_unknown_state() {
    let finding = state_without_vex(
        "GHSA-hodei-test-0001",
        "org.example:lib-b",
        None,
        false,
        Match::Unaffected,
        DependencyKind::Direct,
    );
    assert_eq!(
        finding.state,
        AffectedState::Unknown,
        "without an inventory nobody knows, and that is not 'unaffected'"
    );
    assert!(finding.state.is_unknown());

    // And with an inventory, the state is the one the matching says.
    let finding = state_without_vex(
        "GHSA-hodei-test-0001",
        "org.example:lib-b",
        Some("2.0.0"),
        true,
        Match::Unaffected,
        DependencyKind::Direct,
    );
    assert_eq!(finding.state, AffectedState::Unaffected);

    // And with an inventory and a version that cannot be compared, it is also
    // unknown.
    let finding = state_without_vex(
        "GHSA-hodei-test-0001",
        "org.example:lib-b",
        Some("SNAPSHOT"),
        true,
        Match::Unknown,
        DependencyKind::Direct,
    );
    assert_eq!(finding.state, AffectedState::Unknown);
}

/// And the new evidence updates the case without erasing the history.
#[test]
fn the_new_evidence_updates_the_case_without_erasing_the_history() {
    let now = chrono::Utc::now();
    let affected = state_without_vex(
        "GHSA-hodei-test-0001",
        "org.example:lib-b",
        Some("2.0.0"),
        true,
        Match::Affected,
        DependencyKind::Transitive,
    );
    let mut case = SecurityCase::open(
        "case-1",
        "GHSA-hodei-test-0001",
        vec![affected],
        BlastRadius {
            affected_subjects: Vec::new(),
            depths: Vec::new(),
            affected_deployments: Vec::new(),
            affected_components: Vec::new(),
        },
        VerificationCriteria::new(None),
        now,
    );

    let mut unaffected = state_without_vex(
        "GHSA-hodei-test-0001",
        "org.example:lib-b",
        Some("2.0.0"),
        true,
        Match::Unaffected,
        DependencyKind::Transitive,
    );
    unaffected.vex = Some(hodei_risk::VexReference {
        id: "vex-1".to_string(),
        status: VexStatus::NotAffected,
        verified: true,
    });

    case.record_evidence(unaffected, "a VEX statement says it is not affected", now);

    assert_eq!(
        case.current_state(),
        CaseState::ClosedNotAffected,
        "the state derives from the new evidence"
    );
    assert_eq!(
        case.timeline.len(),
        3,
        "and the timeline has the opening, the evidence and the change"
    );
    assert_eq!(
        case.trigger, "GHSA-hodei-test-0001",
        "the trigger is still there"
    );
    assert_eq!(case.timeline[0].kind, hodei_risk::CaseEventKind::Opened);
}

// ───────────── AC3 (semantic closure): the PURL names the same thing ─────────────

/// An advisory about one package, with the coordinates the feed wrote and
/// the PURL it carries.
fn advisory_about(ecosystem: &str, name: &str, purl: Option<&str>) -> hodei_risk::OsvAdvisory {
    advisory_fixed_at(ecosystem, name, purl, None)
}

/// The same advisory, with the version at which the problem is fixed.
fn advisory_fixed_at(
    ecosystem: &str,
    name: &str,
    purl: Option<&str>,
    fixed: Option<&str>,
) -> hodei_risk::OsvAdvisory {
    let mut package = json!({"ecosystem": ecosystem, "name": name});
    if let Some(purl) = purl {
        package["purl"] = json!(purl);
    }
    let mut events = vec![json!({"introduced": "0"})];
    if let Some(fixed) = fixed {
        events.push(json!({"fixed": fixed}));
    }
    let document = json!({
        "id": "GHSA-purl-correlation",
        "affected": [{
            "package": package,
            "ranges": [{"type": "ECOSYSTEM", "events": events}]
        }]
    })
    .to_string();
    read_osv(&document).expect("the document is read")
}

/// An inventory that holds nothing: the ingestion only needs it present.
fn an_inventory() -> Sbom {
    Sbom {
        format: SbomFormat::CycloneDx17,
        normalizer_version: "1.0.0".to_string(),
        subject: None,
        components: Vec::new(),
        dependencies: Vec::new(),
        source_digest: hodei_evidence::ContentDigest::of_bytes(b"inventory"),
        document_timestamp: None,
    }
}

/// A component of the inventory, by the name the document wrote it, at
/// the version the document gives it.
fn component_at(name: &str, version: &str, purl: Option<&str>) -> InventoryComponent {
    InventoryComponent {
        reference: format!("ref:{name}@{version}"),
        name: name.to_string(),
        version: Some(version.to_string()),
        purl: purl.map(str::to_string),
    }
}

/// A component of the inventory, by the name the document wrote it.
fn component_named(name: &str, purl: Option<&str>) -> InventoryComponent {
    component_at(name, "1.0.0", purl)
}

/// The comparison the ingestion and the projection share, written once:
/// literal equality first, then the rule of the PURL type, and nothing
/// when the rule cannot read the PURL.
#[test]
fn the_purl_comparison_is_exact_and_fail_closed() {
    // Literal equality is equality, not similarity: it stays.
    assert!(matches_package(
        "org.example:lib-b",
        "org.example:lib-b",
        None
    ));

    // A multi-segment Maven group is part of the coordinates: the PURL
    // names the same thing the coordinates of the component name.
    assert!(matches_package(
        "commons-lang3",
        "org.apache.commons:commons-lang3",
        Some("pkg:maven/org/apache/commons/commons-lang3@3.12.0")
    ));

    // And a PURL the rule cannot read names nothing, even when the raw
    // name inside it looks like the component.
    assert!(!matches_package(
        "unrelated",
        "onlyname",
        Some("pkg:maven/onlyname@1.0.0")
    ));
}

/// A Maven advisory whose PURL carries a multi-segment group id names the
/// same thing as the component the inventory writes by its coordinates.
#[test]
fn a_maven_purl_with_a_multi_segment_group_matches_the_coordinates_of_the_component() {
    let advisory = advisory_about(
        "Maven",
        "commons-lang3",
        Some("pkg:maven/org/apache/commons/commons-lang3@3.12.0"),
    );
    let inventory = an_inventory();
    let components = vec![component_named("org.apache.commons:commons-lang3", None)];

    let ingestion = ingest(&advisory, Some(&inventory), &components);

    assert_eq!(
        ingestion.findings.len(),
        1,
        "the PURL names the coordinates the component is written by"
    );
    assert_eq!(
        ingestion.findings[0].component,
        "org.apache.commons:commons-lang3"
    );
}

/// The group id is part of the identity of a Maven artifact: the artifact
/// name alone could be any of the groups that publish one with that name.
#[test]
fn a_maven_purl_does_not_match_the_artifact_name_alone() {
    let advisory = advisory_about(
        "Maven",
        "org.apache.commons:commons-lang3",
        Some("pkg:maven/org/apache/commons/commons-lang3@3.12.0"),
    );
    let inventory = an_inventory();
    let components = vec![component_named("commons-lang3", None)];

    let ingestion = ingest(&advisory, Some(&inventory), &components);

    assert!(
        ingestion.findings.is_empty(),
        "the artifact name alone is not the coordinates the PURL names"
    );
}

/// A scoped npm package is matched by its scoped name, whether the PURL
/// carries the scope percent-encoded or raw.
#[test]
fn a_scoped_npm_purl_matches_the_scoped_name_of_the_component() {
    let inventory = an_inventory();
    let scoped = vec![component_named("@scope/pkg", None)];
    let other_scope = vec![component_named("@other/pkg", None)];

    // The percent-encoded scope of the canonical form decodes.
    let encoded = advisory_about("npm", "pkg", Some("pkg:npm/%40scope/pkg@1.0"));
    let ingestion = ingest(&encoded, Some(&inventory), &scoped);
    assert_eq!(
        ingestion.findings.len(),
        1,
        "the percent-encoded scope decodes into the scope of the name"
    );
    let ingestion = ingest(&encoded, Some(&inventory), &other_scope);
    assert!(
        ingestion.findings.is_empty(),
        "another scope is another thing"
    );

    // And the raw scope is read as a scope, not as the start of a version.
    let raw = advisory_about("npm", "pkg", Some("pkg:npm/@scope/pkg@1.0"));
    let ingestion = ingest(&raw, Some(&inventory), &scoped);
    assert_eq!(
        ingestion.findings.len(),
        1,
        "the raw scope names the same scoped package"
    );
}

/// A PyPI name is normalized the way PEP 503 says, on the PURL side and
/// on nothing else: the canonical name the PURL carries is what the
/// component is compared with.
#[test]
fn a_pypi_purl_matches_the_component_by_its_normalized_name() {
    let advisory = advisory_about("PyPI", "Django_Util", Some("pkg:pypi/Django_Util@1.0"));
    let inventory = an_inventory();
    let components = vec![component_named("django-util", None)];

    let ingestion = ingest(&advisory, Some(&inventory), &components);

    assert_eq!(
        ingestion.findings.len(),
        1,
        "PEP 503 folds the name the PURL carries"
    );
}

/// When the component carries a PURL, the rule of the type decides the
/// identity of the package, and it decides it over the bare names: two
/// readable PURLs that name different packages are two things even when
/// the names coincide, and two that name the same package are one thing
/// even when the names are written differently.
#[test]
fn the_purl_of_the_component_decides_when_both_sides_carry_one() {
    let inventory = an_inventory();

    // Two spellings of the same PyPI package: both PURLs name the same
    // package, and neither name is written the way the other writes it.
    let advisory = advisory_about("PyPI", "Django_Util", Some("pkg:pypi/Django_Util@1.0"));
    let components = vec![component_named(
        "Django Util",
        Some("pkg:pypi/Django.Util@1.0"),
    )];
    let ingestion = ingest(&advisory, Some(&inventory), &components);
    assert_eq!(
        ingestion.findings.len(),
        1,
        "the two PURLs name the same package"
    );

    // And a PURL of another ecosystem is another thing, even when the
    // bare names coincide: the npm foo and the pypi foo are not one.
    let npm = advisory_about("npm", "foo", Some("pkg:npm/foo@1.0"));
    let components = vec![component_named("foo", Some("pkg:pypi/foo@1.0"))];
    let ingestion = ingest(&npm, Some(&inventory), &components);
    assert!(
        ingestion.findings.is_empty(),
        "the bare names coincide and the ecosystems do not: the PURLs veto"
    );
}

/// The identity the PURLs name does not carry a version: an advisory
/// whose PURL says no version still names the package, and the ranges
/// decide whether the version of the component is affected. An advisory
/// without a version and a component with one are not two things.
#[test]
fn an_advisory_purl_without_a_version_still_names_the_component_with_one() {
    let advisory = advisory_fixed_at(
        "Maven",
        "commons-lang3",
        Some("pkg:maven/org/apache/commons/commons-lang3"),
        Some("4.0.0"),
    );
    let inventory = an_inventory();
    let components = vec![component_at(
        "org.apache.commons:commons-lang3",
        "3.12.0",
        Some("pkg:maven/org/apache/commons/commons-lang3@3.12.0"),
    )];

    let ingestion = ingest(&advisory, Some(&inventory), &components);

    assert_eq!(
        ingestion.findings.len(),
        1,
        "one PURL without a version and one with it name the same package"
    );
    assert_eq!(
        ingestion.findings[0].state,
        AffectedState::Affected,
        "3.12.0 is inside the range, and the identity never needed a version"
    );
}

/// Two PURLs of the same package at different versions name one
/// component, and it is the range of the advisory -- never the identity
/// -- that says whether the version of the component is affected.
#[test]
fn different_versions_of_the_same_package_are_one_identity_and_the_range_decides() {
    let advisory = advisory_fixed_at(
        "PyPI",
        "Django_Util",
        Some("pkg:pypi/Django_Util@1.0.0"),
        Some("2.0.0"),
    );
    let inventory = an_inventory();

    // 1.5.0 is inside the range, and the identity did not need the two
    // versions to agree.
    let inside = vec![component_at(
        "django-util",
        "1.5.0",
        Some("pkg:pypi/django-util@1.5.0"),
    )];
    let ingestion = ingest(&advisory, Some(&inventory), &inside);
    assert_eq!(
        ingestion.findings.len(),
        1,
        "the two PURLs name the same package at two versions"
    );
    assert_eq!(
        ingestion.findings[0].state,
        AffectedState::Affected,
        "and the range covers 1.5.0"
    );

    // 2.5.0 is still the same package: the finding is there, and it is
    // the range that says it is fixed.
    let outside = vec![component_at(
        "django-util",
        "2.5.0",
        Some("pkg:pypi/django-util@2.5.0"),
    )];
    let ingestion = ingest(&advisory, Some(&inventory), &outside);
    assert_eq!(
        ingestion.findings.len(),
        1,
        "a fixed version is not a different package"
    );
    assert_eq!(
        ingestion.findings[0].state,
        AffectedState::Unaffected,
        "and the range fixed it at 2.0.0"
    );
}

/// A PURL the rule cannot read is an unsupported identity: nothing is
/// matched by similarity, and nothing is guessed about what it could
/// have been.
#[test]
fn an_unreadable_purl_matches_nothing_by_similarity() {
    let inventory = an_inventory();

    // The PURL says Maven and carries no namespace: the rule refuses it,
    // and the raw name inside it must not slip through by looking like
    // the component.
    let unreadable = advisory_about("Maven", "unrelated", Some("pkg:maven/onlyname@1.0.0"));
    let ingestion = ingest(
        &unreadable,
        Some(&inventory),
        &[component_named("onlyname", None)],
    );
    assert!(
        ingestion.findings.is_empty(),
        "a PURL the rule cannot read names nothing"
    );

    // A type the rule does not know is read by the general rule, and the
    // general rule is equality: nothing is folded and nothing is guessed.
    let unknown_type = advisory_about(
        "Unknown",
        "unrelated",
        Some("pkg:sometype/Some_Package@1.0"),
    );
    let ingestion = ingest(
        &unknown_type,
        Some(&inventory),
        &[component_named("Some-Package", None)],
    );
    assert!(
        ingestion.findings.is_empty(),
        "the general rule is equality, not similarity"
    );

    // And without a PURL, names that are written differently are
    // different names.
    let purlless = advisory_about("Maven", "org.example:lib-a", None);
    let ingestion = ingest(
        &purlless,
        Some(&inventory),
        &[component_named("lib-a", None)],
    );
    assert!(
        ingestion.findings.is_empty(),
        "no PURL, no coordinates, no match"
    );
}

/// The AFFECTED_BY relation of the graph is written by the same decision
/// the ingestion makes: the Maven PURL with a multi-segment group reaches
/// the component of the inventory.
#[test]
fn the_affected_by_relation_uses_the_same_purl_decision() {
    let tenant = hrn("hrn:hodei:artifacts:eu-west-1:acme:Artifact/web-1.0.0");
    let inventory = Sbom {
        format: SbomFormat::CycloneDx17,
        normalizer_version: "1.0.0".to_string(),
        subject: None,
        components: vec![SbomComponent {
            reference: "commons-lang3".to_string(),
            name: "org.apache.commons:commons-lang3".to_string(),
            version: Some("3.12.0".to_string()),
            kind: ComponentKind::Library,
            identities: Vec::new(),
        }],
        dependencies: Vec::new(),
        source_digest: hodei_evidence::ContentDigest::of_bytes(b"inventory"),
        document_timestamp: None,
    };
    let advisory = advisory_about(
        "Maven",
        "commons-lang3",
        Some("pkg:maven/org/apache/commons/commons-lang3@3.12.0"),
    );

    let changes = project(
        &tenant,
        &tenant,
        &inventory,
        Some(&advisory),
        hodei_evidence::EvidenceId::new("ev-purl"),
        chrono::Utc::now(),
    );

    let affected_by: Vec<_> = changes
        .relations
        .iter()
        .filter(|relation| relation.relation == RelationType::AffectedBy)
        .collect();
    assert_eq!(
        affected_by.len(),
        1,
        "the PURL of the advisory names the component of the inventory"
    );
    assert_eq!(
        affected_by[0].from,
        component_hrn(&tenant, "org.apache.commons:commons-lang3")
    );
    assert_eq!(
        affected_by[0].to,
        vulnerability_hrn(&tenant, "GHSA-purl-correlation")
    );
}
