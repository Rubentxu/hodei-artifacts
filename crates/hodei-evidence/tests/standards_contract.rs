//! The contract of the standards that Hodei reads.
//!
//! The standards enter Hodei through local normalizers and conformance
//! fixtures, before any vendor connector is commissioned. These tests are
//! that conformance suite: they read the real fixtures and they say what
//! the product may rely on.
//!
//! # Guarantees
//!
//! - S1 A CycloneDX 1.7 document is read into Hodei's own model, with its
//!   components, its identities and its dependencies.
//! - S2 An SPDX 3.0 document that says the same things is read into the
//!   **same** facts. The compatibility path is a second normalizer, not a
//!   second model.
//! - S3 The document is never rewritten: the facts carry the digest of the
//!   document they came from.
//! - S4 An in-toto attestation is read **and verified**. A signature that
//!   holds is a proof; one that does not is an invalid attestation with a
//!   reason.
//! - S5 The verification is real: the signature is checked against the key
//!   of its issuer, over the DSSE pre-authentication encoding.
//! - S6 An attestation that does not speak about the artefact it is offered
//!   for is refused, with the reason.
//! - S7 The correlation of identities carries a confidence, and a mapping
//!   that was not confirmed is a hint that may not be used as a verdict.
//! - S8 The version of the normalizer is part of the facts, so a document
//!   read by two versions is two pieces of evidence and not one.
//! - S9 A PURL is read by the grammar of its ecosystem: pypi names are PEP
//!   503 normalized, npm and maven names keep their case, golang and deb
//!   names are lowercased, rpm names keep their case and their namespace is
//!   lowercased, and a namespace may have several segments.
//! - S10 The qualifiers and the subpath keep their meaning, and a PURL this
//!   version cannot read stays an explicit unsupported identity: it is
//!   never truncated into a name that would be false.
//! - S11 The correlation carries the version of the rule it compared with,
//!   the original evidence is never rewritten by a change of rule, and the
//!   collisions of the projection are deterministic and versioned.

use hodei_evidence::domain::standards::attestation::{
    AttestationVerification, SLSA_PROVENANCE_PREDICATE_TYPE, SignatureFailure,
};
use hodei_evidence::domain::standards::identity::{
    ExternalIdentity, IdentityNamespace, MappingConfidence,
};
use hodei_evidence::domain::standards::sbom::SbomFormat;
use hodei_evidence::standards::attestation::{bind_to_subject, read_attestation};
use hodei_evidence::standards::correlation::{
    correlate_identities, correlate_inventory, gather_identities, read_purl, CorrelationBasis,
    PurlError, PURL_CANONICALIZATION_VERSION,
};
use hodei_evidence::standards::dsse::{KeyRing, VerificationKey, pae, verify_envelope};
use hodei_evidence::standards::inventory::{read_cyclonedx_17, read_spdx_30};
use std::collections::BTreeMap;

/// The CycloneDX fixture of the conformance suite.
const CYCLONEDX: &str = include_str!("fixtures/standards/cyclonedx-1.7.json");

/// The SPDX fixture of the conformance suite.
const SPDX: &str = include_str!("fixtures/standards/spdx-3.0.json");

/// The attestation signed with the key of the suite.
const ATTESTATION: &str = include_str!("fixtures/standards/attestation.dsse.json");

/// The same attestation with a signature that does not hold.
const ATTESTATION_INVALID: &str = include_str!("fixtures/standards/attestation-invalid.dsse.json");

/// The same attestation with a key that the deployment does not know.
const ATTESTATION_UNKNOWN_KEY: &str =
    include_str!("fixtures/standards/attestation-unknown-key.dsse.json");

/// The raw public point of the key of the suite.
const KEY_POINT_HEX: &str = include_str!("fixtures/standards/signing-key-public-point.hex");

/// The identifier of the key of the suite.
const KEY_ID: &str = "test-key-p256-01";

/// The digest of the subject the fixtures are about.
const SUBJECT_DIGEST: &str = "ac9da485d6eac8c161117ecd4155cf50bdb330c8241234d669aef1edba265a06";

/// The key ring of the suite: the one key the fixtures were signed with.
fn the_key_ring() -> KeyRing {
    let point: Vec<u8> = KEY_POINT_HEX
        .trim()
        .as_bytes()
        .chunks(2)
        .map(|pair| {
            let text = std::str::from_utf8(pair).expect("the hexadecimal is text");
            u8::from_str_radix(text, 16).expect("the hexadecimal is a byte")
        })
        .collect();

    KeyRing::with_key(VerificationKey {
        key_id: KEY_ID.to_string(),
        point,
    })
}

/// S1 A CycloneDX 1.7 document is read into Hodei's own model.
#[test]
fn s1_a_cyclonedx_document_is_read_into_the_native_model() {
    let inventory = read_cyclonedx_17(CYCLONEDX).expect("the document is read");

    assert_eq!(inventory.format, SbomFormat::CycloneDx17);

    // The subject: what the document is about.
    let subject = inventory
        .subject
        .as_ref()
        .expect("the document has a subject");
    assert_eq!(subject.name, "web");
    assert_eq!(subject.version.as_deref(), Some("1.0.0"));
    assert_eq!(
        subject
            .identities
            .iter()
            .find(|identity| identity.namespace == IdentityNamespace::Purl)
            .map(|identity| identity.value.as_str()),
        Some("pkg:oci/web@sha256:ac9da485d6eac8c161117ecd4155cf50bdb330c8241234d669aef1edba265a06")
    );

    // The subject is also a component, because the dependencies of the
    // document start at it.
    assert!(
        inventory.component(&subject.reference).is_some(),
        "the subject is a component of the inventory"
    );

    // The components, with their identities.
    let lib_a = inventory
        .component("pkg:maven/org.example/lib-a@1.2.3")
        .expect("the component is there");
    assert_eq!(lib_a.name, "lib-a");
    assert_eq!(lib_a.version.as_deref(), Some("1.2.3"));
    assert_eq!(lib_a.purl(), Some("pkg:maven/org.example/lib-a@1.2.3"));

    // A component with a digest has it, and the digest is the identity of
    // the bytes.
    let lib_b = inventory
        .component("pkg:maven/org.example/lib-b@2.0.0")
        .expect("the component is there");
    let digest = lib_b.digest().expect("the component has a digest");
    assert_eq!(
        digest.value,
        "7228493599080d271c0d276600ae9a03ee0b154e853d9ff7689568ad0d73079d"
    );

    // The dependencies, and the walk that follows them.
    assert_eq!(
        inventory.dependencies_of("pkg:maven/org.example/lib-a@1.2.3"),
        vec!["pkg:maven/org.example/lib-b@2.0.0".to_string()]
    );
    let transitive = inventory.transitive_dependencies("pkg:maven/org.example/lib-a@1.2.3");
    assert!(
        transitive.contains(&"pkg:golang/github.com/example/lib-c@v1.4.2".to_string()),
        "the walk reaches the transitive dependency: {transitive:?}"
    );
}

/// S1 A component whose identity cannot be determined keeps no identity.
///
/// The document says a name and a version and nothing else. Hodei does
/// not invent an identity for it, because an invented identity is a
/// correlation that nobody made.
#[test]
fn s1_a_component_without_an_identity_keeps_none() {
    let inventory = read_cyclonedx_17(CYCLONEDX).expect("the document is read");
    let unknown = inventory
        .component("lib-unknown")
        .expect("the component is there");
    assert!(unknown.identities.is_empty());
    assert_eq!(unknown.purl(), None);
    assert_eq!(unknown.digest(), None);
}

/// S2 The SPDX compatibility path produces the same facts.
#[test]
fn s2_the_spdx_document_produces_the_same_facts() {
    let cyclonedx = read_cyclonedx_17(CYCLONEDX).expect("the document is read");
    let spdx = read_spdx_30(SPDX).expect("the document is read");

    assert_eq!(spdx.format, SbomFormat::Spdx30);

    // The subject is the same thing.
    let subject = spdx.subject.as_ref().expect("the document has a subject");
    assert_eq!(subject.name, "web");
    assert_eq!(subject.version.as_deref(), Some("1.0.0"));

    // The components are the same components, with the same identities.
    for component in &cyclonedx.components {
        let counterpart = spdx
            .components
            .iter()
            .find(|candidate| candidate.name == component.name)
            .unwrap_or_else(|| panic!("the SPDX document has {}", component.name));

        let purl_of = |component: &hodei_evidence::domain::standards::sbom::SbomComponent| {
            component.purl().map(str::to_string)
        };
        assert_eq!(
            purl_of(component),
            purl_of(counterpart),
            "both documents name {} the same way",
            component.name
        );

        let digest_of = |component: &hodei_evidence::domain::standards::sbom::SbomComponent| {
            component.digest().map(|digest| digest.value)
        };
        assert_eq!(
            digest_of(component),
            digest_of(counterpart),
            "both documents give {} the same digest",
            component.name
        );
    }

    // And the dependencies are the same dependencies. The comparison is
    // over the **identities** the edges join, and not over the references
    // of the documents: a reference is the key a document uses to name a
    // component, and the two documents use different keys for the same
    // component. A component may also be named by more than one identity,
    // and the two documents do not name it by the same one.
    let identities_of = |inventory: &hodei_evidence::domain::standards::sbom::Sbom,
                         reference: &str|
     -> Vec<String> {
        inventory
            .component(reference)
            .map(|component| {
                component
                    .identities
                    .iter()
                    .map(|identity| format!("{}:{}", identity.namespace, identity.value))
                    .collect()
            })
            .unwrap_or_default()
    };

    let edges = |inventory: &hodei_evidence::domain::standards::sbom::Sbom| {
        let mut edges: Vec<(Vec<String>, Vec<String>)> = Vec::new();
        for dependency in &inventory.dependencies {
            for target in &dependency.depends_on {
                edges.push((
                    identities_of(inventory, &dependency.reference),
                    identities_of(inventory, target),
                ));
            }
        }
        edges
    };

    let cyclonedx_edges = edges(&cyclonedx);
    let spdx_edges = edges(&spdx);

    assert_eq!(
        cyclonedx_edges.len(),
        3,
        "the CycloneDX document has three dependency edges: {cyclonedx_edges:?}"
    );
    assert_eq!(spdx_edges.len(), 3, "and so has the SPDX one");

    // Every edge of the CycloneDX document has an edge of the SPDX one
    // that joins the same identities, and the other way round.
    let joins = |left: &Vec<String>, right: &Vec<String>| {
        left.iter().any(|identity| right.contains(identity))
    };
    for (from, to) in &cyclonedx_edges {
        assert!(
            spdx_edges
                .iter()
                .any(|(other_from, other_to)| joins(from, other_from) && joins(to, other_to)),
            "both documents say the same dependencies over the same identities"
        );
    }
    for (from, to) in &spdx_edges {
        assert!(
            cyclonedx_edges
                .iter()
                .any(|(other_from, other_to)| joins(from, other_from) && joins(to, other_to)),
            "and the other way round"
        );
    }
}

/// S3 The document is never rewritten.
///
/// The facts carry the digest of the document they came from, so the
/// document can always be found again and compared byte for byte.
#[test]
fn s3_the_facts_carry_the_digest_of_the_document() {
    use hodei_evidence::ContentDigest;

    let inventory = read_cyclonedx_17(CYCLONEDX).expect("the document is read");
    assert_eq!(
        inventory.source_digest,
        ContentDigest::of_bytes(CYCLONEDX.as_bytes())
    );

    let spdx = read_spdx_30(SPDX).expect("the document is read");
    assert_eq!(spdx.source_digest, ContentDigest::of_bytes(SPDX.as_bytes()));
}

/// S3 The moment the document was made is a fact of its own.
///
/// The measure of the standards (SPIKE-005) found it missing: the
/// freshness of the evidence needs to know when the document was made, and
/// a normalizer that drops the moment loses it for good. Both documents
/// say the same moment, and it is not the moment Hodei read them.
#[test]
fn s3_the_moment_the_document_was_made_is_kept() {
    let cyclonedx = read_cyclonedx_17(CYCLONEDX).expect("the document is read");
    let spdx = read_spdx_30(SPDX).expect("the document is read");

    let moment = cyclonedx
        .document_timestamp
        .expect("the document says when it was made");
    assert_eq!(
        moment.to_rfc3339(),
        "2026-03-04T10:15:00+00:00",
        "the CycloneDX document says when it was made"
    );
    assert_eq!(
        spdx.document_timestamp,
        Some(moment),
        "and the SPDX document says the same moment"
    );
}

/// S4 An attestation whose signature holds is a proof.
#[test]
fn s4_an_attestation_whose_signature_holds_is_a_proof() {
    let attestation = read_attestation(ATTESTATION, &the_key_ring()).expect("the envelope is read");

    assert!(
        attestation.verification.proves(),
        "the attestation is a proof: {}",
        attestation.verification
    );
    assert_eq!(
        attestation.verification,
        AttestationVerification::Verified {
            key_id: KEY_ID.to_string()
        }
    );
}

/// S4 The statement is read, and it is the one that was signed.
#[test]
fn s4_the_statement_says_what_the_build_was() {
    let attestation = read_attestation(ATTESTATION, &the_key_ring()).expect("the envelope is read");

    assert_eq!(
        attestation.statement.predicate_type,
        SLSA_PROVENANCE_PREDICATE_TYPE
    );
    assert_eq!(
        attestation.statement.predicate.build_type,
        "https://example.invalid/buildtypes/release/v1"
    );
    assert_eq!(
        attestation.statement.predicate.builder_id,
        "https://example.invalid/builders/ci-runner"
    );
    assert_eq!(
        attestation.statement.predicate.invocation_id,
        "example-invocation-01"
    );
    assert_eq!(
        attestation.statement.predicate.resolved_dependencies.len(),
        1
    );
}

/// S5 The verification is real: a signature that was altered does not hold.
#[test]
fn s5_a_signature_that_was_altered_is_invalid_with_its_reason() {
    let attestation =
        read_attestation(ATTESTATION_INVALID, &the_key_ring()).expect("the envelope is read");

    assert!(
        !attestation.verification.proves(),
        "an altered signature is not a proof"
    );
    assert_eq!(
        attestation.verification,
        AttestationVerification::Invalid {
            reason: SignatureFailure::SignatureDoesNotMatch
        }
    );
    assert_eq!(
        attestation.verification.reason(),
        Some(&SignatureFailure::SignatureDoesNotMatch),
        "the reason says what went wrong"
    );
}

/// S5 The signature is over the pre-authentication encoding, not over the
/// payload bytes.
///
/// An envelope whose payload was changed but whose signature was not is
/// invalid: the type is part of what was signed.
#[test]
fn s5_the_signature_covers_the_payload_type_as_well() {
    use hodei_evidence::domain::standards::attestation::DsseEnvelope;

    let envelope: DsseEnvelope = serde_json::from_str(ATTESTATION).expect("the envelope is read");
    let outcome = verify_envelope(&envelope, &the_key_ring());
    assert!(outcome.verification.proves());

    // The same payload under another type does not verify: the bytes that
    // were signed say what the payload means.
    let mut other = envelope.clone();
    other.payload_type = "application/octet-stream".to_string();
    let outcome = verify_envelope(&other, &the_key_ring());
    assert!(
        !outcome.verification.proves(),
        "a signature over another payload type does not hold"
    );
}

/// S5 A key the deployment does not know is a failure of the trust, not a
/// bad signature.
///
/// The two failures lead to different repairs, so they are reported
/// differently.
#[test]
fn s5_an_unknown_key_is_not_reported_as_a_bad_signature() {
    let attestation =
        read_attestation(ATTESTATION_UNKNOWN_KEY, &the_key_ring()).expect("the envelope is read");

    assert!(!attestation.verification.proves());
    assert_eq!(
        attestation.verification,
        AttestationVerification::Unverified {
            reason: SignatureFailure::UnknownKey("test-key-p256-unknown".to_string())
        }
    );
}

/// S6 An attestation that does not speak about the artefact is refused.
#[test]
fn s6_an_attestation_about_another_artefact_is_refused() {
    let mut attestation =
        read_attestation(ATTESTATION, &the_key_ring()).expect("the envelope is read");

    assert!(
        bind_to_subject(&mut attestation, "sha256", SUBJECT_DIGEST).is_ok(),
        "the attestation speaks about the artefact it was signed for"
    );

    let error = bind_to_subject(&mut attestation, "sha256", &"0".repeat(64))
        .expect_err("the attestation does not speak about another artefact");
    assert!(
        matches!(error, SignatureFailure::SubjectMismatch { .. }),
        "the reason says what did not match: {error}"
    );
}

/// S7 The correlation of identities carries a confidence.
///
/// Two spellings of the same Maven coordinates differ only in the slashes
/// the grammar does not read; the case of the group id and of the artifact
/// id is part of what the coordinates are.
#[test]
fn s7_two_spellings_of_the_same_purl_are_correlated_with_certainty() {
    use hodei_evidence::domain::standards::identity::ExternalIdentity;

    let one = ExternalIdentity::confirmed(
        IdentityNamespace::Purl,
        "pkg://maven/org.example/lib-a@1.2.3",
        "ev-1",
    );
    let other = ExternalIdentity::confirmed(
        IdentityNamespace::Purl,
        "pkg:maven/org.example/lib-a@1.2.3",
        "ev-2",
    );

    let correlation = correlate_identities(&one, &other).expect("the correlation");
    assert!(correlation.same);
    assert_eq!(correlation.confidence, MappingConfidence::Deterministic);
    assert!(correlation.is_verdict());
    assert_eq!(
        correlation.basis,
        CorrelationBasis::CanonicalRule {
            rule: PURL_CANONICALIZATION_VERSION.to_string()
        }
    );
}

/// S7 A mapping that was not confirmed is a hint, and not a verdict.
///
/// The M2 UAT says it: "Ambiguous mapping remains ambiguous and cannot
/// silently satisfy trust requirements."
#[test]
fn s7_a_mapping_that_was_not_confirmed_is_not_a_verdict() {
    use hodei_evidence::domain::standards::identity::ExternalIdentity;

    // A name that only one source says is a hint.
    let sources = vec![BTreeMap::from([(
        IdentityNamespace::Purl,
        "pkg:maven/org.example/lib-a@1.2.3".to_string(),
    )])];
    let identities = gather_identities(&sources);
    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].confidence, MappingConfidence::Unconfirmed);
    assert!(
        !identities[0].is_verdict(),
        "a hint may not be used as a verdict"
    );

    // A name that two sources agree on was confirmed.
    let agreed = vec![
        BTreeMap::from([(
            IdentityNamespace::Purl,
            "pkg:maven/org.example/lib-a@1.2.3".to_string(),
        )]),
        BTreeMap::from([(
            IdentityNamespace::Purl,
            "pkg:maven/org.example/lib-a@1.2.3".to_string(),
        )]),
    ];
    let identities = gather_identities(&agreed);
    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].confidence, MappingConfidence::Confirmed);
    assert!(identities[0].is_verdict());

    // And a mapping that nobody confirmed is not a verdict either.
    let hint =
        ExternalIdentity::unconfirmed(IdentityNamespace::Purl, "pkg:maven/org.example/lib-a@1.2.3");
    assert!(!hint.is_verdict());
}

/// S7 The correlation of a component with an artefact keeps the confidence
/// of each answer.
#[test]
fn s7_the_correlation_of_a_component_keeps_its_confidence() {
    use hodei_evidence::domain::standards::identity::ExternalIdentity;

    let inventory = read_cyclonedx_17(CYCLONEDX).expect("the document is read");
    let artifact = vec![ExternalIdentity::confirmed(
        IdentityNamespace::Purl,
        "pkg:maven/org.example/lib-a@1.2.3",
        "ev-1",
    )];

    let correlated = correlate_inventory(&inventory, &artifact);

    let lib_a = correlated
        .iter()
        .find(|component| component.name == "lib-a")
        .expect("the component is correlated");
    assert!(
        lib_a.is_verdict(),
        "a component correlated by a deterministic rule is a verdict"
    );

    let lib_c = correlated
        .iter()
        .find(|component| component.name == "lib-c")
        .expect("the component is correlated");
    assert!(
        !lib_c.is_verdict(),
        "a component that was not correlated is not a verdict"
    );
}

/// S8 The version of the normalizer is part of the facts.
#[test]
fn s8_the_version_of_the_normalizer_is_part_of_the_facts() {
    let cyclonedx = read_cyclonedx_17(CYCLONEDX).expect("the document is read");
    let spdx = read_spdx_30(SPDX).expect("the document is read");

    assert!(!cyclonedx.normalizer_version.is_empty());
    assert!(!spdx.normalizer_version.is_empty());

    // The identity of a normalization is the pair --the normalizer and its
    // version-- and the two documents were read by two normalizers. So the
    // same bytes read by the two are two pieces of evidence and not one,
    // and the idempotency key says so.
    assert_ne!(
        cyclonedx.format, spdx.format,
        "each format has its own normalizer"
    );
    assert_eq!(cyclonedx.normalizer_version, "2.0.0");
    assert_eq!(spdx.normalizer_version, "1.0.0");
}

#[test]
fn cyclonedx_preserves_explicit_empty_dependencies_but_not_undeclared_ones() {
    let document = r#"{"bomFormat":"CycloneDX","specVersion":"1.7","metadata":{"component":{"bom-ref":"root","name":"root"}},"dependencies":[{"ref":"empty","dependsOn":[]},{"ref":"unknown"},{"ref":"root","dependsOn":["empty"]}]}"#;
    let inventory = read_cyclonedx_17(document).unwrap();
    assert_eq!(inventory.declared_dependencies_of("empty"), Some(&[][..]));
    assert_eq!(inventory.declared_dependencies_of("unknown"), None);
    assert_eq!(inventory.declared_dependencies_of("absent"), None);
    assert_eq!(inventory.dependencies_of("root"), vec!["empty"]);
    let roundtrip = serde_json::from_str::<hodei_evidence::domain::standards::sbom::Sbom>(
        &serde_json::to_string(&inventory).unwrap(),
    )
    .unwrap();
    assert_eq!(roundtrip.declared_dependencies_of("empty"), Some(&[][..]));
    assert_eq!(roundtrip.declared_dependencies_of("unknown"), None);
    assert_eq!(
        roundtrip.source_digest,
        hodei_evidence::ContentDigest::of_bytes(document.as_bytes())
    );
}

#[test]
fn cyclonedx_rejects_a_malformed_dependency_row_instead_of_dropping_it() {
    use hodei_evidence::standards::inventory::InventoryError;
    let document = r#"{"bomFormat":"CycloneDX","specVersion":"1.7","metadata":{"component":{"bom-ref":"root","name":"root"}},"dependencies":[{"ref":"empty","dependsOn":[]},{"ref":"invalid","dependsOn":[null]},{"ref":"root","dependsOn":["empty"]}]}"#;
    assert!(matches!(
        read_cyclonedx_17(document),
        Err(InventoryError::InvalidDependencyDeclaration)
    ));
}

#[test]
fn cyclonedx_compositions_keep_subject_and_scope_without_inferring_completeness() {
    use hodei_evidence::standards::inventory::read_cyclonedx_compositions;
    let document = r#"{"bomFormat":"CycloneDX","specVersion":"1.7","metadata":{"component":{"bom-ref":"root","name":"root"}},"compositions":[{"aggregate":"incomplete","assemblies":["root"]},{"aggregate":"complete","dependencies":["other"]},{"aggregate":"complete","assemblies":[null]}]}"#;
    let compositions = read_cyclonedx_compositions(document).unwrap();
    assert_eq!(compositions.len(), 2);
    assert_eq!(compositions[0].aggregate, "incomplete");
    assert_eq!(compositions[0].assemblies, ["root"]);
    assert!(compositions[0].dependencies.is_empty());
    assert_eq!(compositions[1].aggregate, "complete");
    assert!(compositions[1].assemblies.is_empty());
    assert_eq!(compositions[1].dependencies, ["other"]);
    assert!(read_cyclonedx_compositions(CYCLONEDX).unwrap().is_empty());
}

/// S9 Each ecosystem is read by its own rule.
///
/// The table is the corpus the conformance suite relies on: the canonical
/// form is what two PURLs of the same ecosystem are compared by, and it
/// carries every part that names the thing.
#[test]
fn s9_the_purl_grammar_reads_each_ecosystem_by_its_own_rules() {
    let corpus: &[(&str, &str)] = &[
        // The extra slashes after the scheme are not significant.
        (
            "pkg://maven/org.example/lib-a@1.2.3",
            "pkg:maven/org.example/lib-a@1.2.3",
        ),
        // Maven keeps the case of the group id and of the artifact id.
        (
            "pkg:Maven/Org.Example/Lib-A@1.2.3",
            "pkg:maven/Org.Example/Lib-A@1.2.3",
        ),
        // A Maven group may arrive as several namespace segments.
        (
            "pkg:maven/org/apache/commons/commons-lang3@3.12.0",
            "pkg:maven/org/apache/commons/commons-lang3@3.12.0",
        ),
        // PyPI has no namespace, and its name is PEP 503 normalized.
        ("pkg:pypi/Django_Util@1.0", "pkg:pypi/django-util@1.0"),
        ("pkg:pypi/django..util@1.0", "pkg:pypi/django-util@1.0"),
        // npm keeps the case, and the `@` of a scope is always encoded.
        (
            "pkg:npm/%40Angular/Animation@12.3.1",
            "pkg:npm/%40Angular/Animation@12.3.1",
        ),
        (
            "pkg:npm/@Angular/Animation@12.3.1",
            "pkg:npm/%40Angular/Animation@12.3.1",
        ),
        // A Go module path is lowercase.
        (
            "pkg:golang/github.com/pkg/Errors@v0.9.1",
            "pkg:golang/github.com/pkg/errors@v0.9.1",
        ),
        // A Go major version suffix is a segment of the module path.
        (
            "pkg:golang/github.com/example/lib-c/v2@v2.1.0",
            "pkg:golang/github.com/example/lib-c/v2@v2.1.0",
        ),
        // The Debian vendor and the name are lowercase, the qualifiers are
        // sorted by key, and the epoch stays inside the version.
        (
            "pkg:deb/Debian/curl@7.50.3-1?distro=jessie&arch=i386",
            "pkg:deb/debian/curl@7.50.3-1?arch=i386&distro=jessie",
        ),
        (
            "pkg:deb/debian/attr@1:2.4.47-2?arch=source",
            "pkg:deb/debian/attr@1:2.4.47-2?arch=source",
        ),
        // An RPM names its vendor in lowercase and keeps the case of the
        // name; the epoch is a qualifier of its own.
        (
            "pkg:rpm/Fedora/CenterIM@4.22.10-1.el6?epoch=1&arch=i686",
            "pkg:rpm/fedora/CenterIM@4.22.10-1.el6?arch=i686&epoch=1",
        ),
        // A qualifier value keeps what it says, encoded or not.
        (
            "pkg:maven/org.example/lib-a@1.2.3?repository_url=https:%2F%2Fmaven.google.com",
            "pkg:maven/org.example/lib-a@1.2.3?repository_url=https:%2F%2Fmaven.google.com",
        ),
        // The subpath keeps its meaning.
        (
            "pkg:golang/google.golang.org/genproto#googleapis/api/annotations",
            "pkg:golang/google.golang.org/genproto#googleapis/api/annotations",
        ),
        ("pkg:pypi/django@1.11.1#egg=django", "pkg:pypi/django@1.11.1#egg=django"),
    ];
    for (input, expected) in corpus {
        let projection =
            read_purl(input).unwrap_or_else(|error| panic!("{input} is read: {error}"));
        assert_eq!(projection.canonical, *expected, "the canonical form of {input}");
        assert_eq!(projection.rule_version, PURL_CANONICALIZATION_VERSION);
    }
}

/// S9 Two npm names that differ in case are two packages, and the
/// correlation says so under the rule instead of merging them.
#[test]
fn s9_two_npm_names_that_differ_in_case_are_not_the_same_package() {
    let one = ExternalIdentity::confirmed(IdentityNamespace::Purl, "pkg:npm/Foo@1.0.0", "ev-1");
    let other = ExternalIdentity::confirmed(IdentityNamespace::Purl, "pkg:npm/foo@1.0.0", "ev-2");

    let correlation = correlate_identities(&one, &other).expect("the correlation");
    assert!(!correlation.same);
    assert!(!correlation.is_verdict());
    assert_eq!(
        correlation.basis,
        CorrelationBasis::CanonicalRule {
            rule: PURL_CANONICALIZATION_VERSION.to_string()
        }
    );
}

/// S10 Two PURLs of the same ecosystem are the same thing when their rule
/// folds them into one canonical form, and they are two things when it does
/// not. A qualifier that carries a value is never dropped.
#[test]
fn s10_equivalent_purls_fold_together_and_different_purls_stay_apart() {
    let same: &[(&str, &str)] = &[
        // PEP 503 folds the case and the separators of a PyPI name.
        ("pkg:pypi/Django.Util@1.0", "pkg:pypi/django_util@1.0"),
        // The `@` of an npm scope may arrive raw or encoded.
        (
            "pkg:npm/@angular/animation@12.3.1",
            "pkg:npm/%40angular/animation@12.3.1",
        ),
        // The qualifiers are sorted by key, and an empty value is absent.
        (
            "pkg:deb/debian/curl@7.50.3-1?arch=i386&distro=jessie",
            "pkg:deb/debian/curl@7.50.3-1?distro=jessie&arch=i386",
        ),
        (
            "pkg:maven/org.example/lib-a@1.2.3",
            "pkg:maven/org.example/lib-a@1.2.3?classifier=",
        ),
        // A qualifier value may arrive encoded or raw.
        (
            "pkg:maven/groovy/groovy@1.0?repository_url=https:%2F%2Fmaven.google.com",
            "pkg:maven/groovy/groovy@1.0?repository_url=https://maven.google.com",
        ),
    ];
    for (one, other) in same {
        assert_eq!(
            read_purl(one).expect(one).canonical,
            read_purl(other).expect(other).canonical,
            "{one} and {other} are the same package"
        );
    }

    let different: &[(&str, &str)] = &[
        // npm names are case sensitive: case alone is not a fold.
        ("pkg:npm/Foo@1.0.0", "pkg:npm/foo@1.0.0"),
        // Maven group ids and artifact ids are case sensitive.
        (
            "pkg:Maven/Org.Example/Lib-A@1.2.3",
            "pkg:maven/org.example/lib-a@1.2.3",
        ),
        // An architecture is part of what a Debian package is.
        (
            "pkg:deb/debian/curl@7.50.3-1?arch=i386",
            "pkg:deb/debian/curl@7.50.3-1?arch=amd64",
        ),
        // A version carries the epoch it carries.
        ("pkg:deb/debian/attr@1:2.4.47-2", "pkg:deb/debian/attr@2.4.47-2"),
        // The `debian/-` namespace is its own namespace, not no namespace.
        (
            "pkg:deb/debian/-/curl@7.50.3-1?arch=i386",
            "pkg:deb/debian/curl@7.50.3-1?arch=i386",
        ),
        // A Go major version suffix is part of the module path.
        (
            "pkg:golang/github.com/example/lib-c/v2@v2.1.0",
            "pkg:golang/github.com/example/lib-c@v2.1.0",
        ),
        // A subpath points somewhere else.
        ("pkg:pypi/django@1.11.1#egg=django", "pkg:pypi/django@1.11.1"),
    ];
    for (one, other) in different {
        assert_ne!(
            read_purl(one).expect(one).canonical,
            read_purl(other).expect(other).canonical,
            "{one} and {other} are two different packages"
        );
    }
}

/// S10 A name this version cannot read stays an explicit unsupported
/// identity: the parser says why, and nothing is truncated into a name that
/// would be false.
#[test]
fn s10_a_purl_this_version_cannot_read_stays_explicit() {
    let unreadable: &[(&str, PurlError)] = &[
        (
            "notapurl",
            PurlError::MissingScheme("notapurl".to_string()),
        ),
        ("pkg:", PurlError::MissingType("pkg:".to_string())),
        ("pkg:npm", PurlError::MissingName("pkg:npm".to_string())),
        (
            "pkg:maven/g/a@",
            PurlError::EmptyVersion("pkg:maven/g/a@".to_string()),
        ),
        (
            "pkg:maven/g//a@1",
            PurlError::EmptyNamespaceSegment("pkg:maven/g//a@1".to_string()),
        ),
        (
            "pkg:maven/lib-a@1.2.3",
            PurlError::NamespaceRequired("pkg:maven/lib-a@1.2.3".to_string()),
        ),
        (
            "pkg:golang/lib-c@v1.4.2",
            PurlError::NamespaceRequired("pkg:golang/lib-c@v1.4.2".to_string()),
        ),
        (
            "pkg:pypi/some/django@1.11.1",
            PurlError::NamespaceNotAllowed("pkg:pypi/some/django@1.11.1".to_string()),
        ),
        (
            "pkg:maven/g/a@1?=x",
            PurlError::InvalidQualifierKey("pkg:maven/g/a@1?=x".to_string()),
        ),
        (
            "pkg:maven/g/a@1?arch",
            PurlError::InvalidQualifier("pkg:maven/g/a@1?arch".to_string()),
        ),
        (
            "pkg:maven/g/a@1?arch=i386&arch=amd64",
            PurlError::InvalidQualifier("pkg:maven/g/a@1?arch=i386&arch=amd64".to_string()),
        ),
        (
            "pkg:golang/github.com/g/n#../etc",
            PurlError::InvalidSubpathSegment("pkg:golang/github.com/g/n#../etc".to_string()),
        ),
        (
            "pkg:npm/%zz/name",
            PurlError::InvalidPercentEncoding("pkg:npm/%zz/name".to_string()),
        ),
    ];
    for (input, expected) in unreadable {
        assert_eq!(read_purl(input), Err(expected.clone()), "{input} is not read");
    }
}

/// S11 The correlation carries the rule it compared with, and the evidence
/// of both sides is kept as the sources said it.
#[test]
fn s11_the_correlation_carries_the_rule_and_keeps_the_evidence() {
    let one = ExternalIdentity::confirmed(
        IdentityNamespace::Purl,
        "pkg:pypi/Django_Util@1.0",
        "sbom-document-1",
    );
    let other = ExternalIdentity::confirmed(
        IdentityNamespace::Purl,
        "pkg:pypi/django-util@1.0",
        "registry-feed-2",
    );

    let correlation = correlate_identities(&one, &other).expect("the correlation");
    assert!(correlation.same);
    assert!(correlation.is_verdict());
    assert_eq!(
        correlation.basis,
        CorrelationBasis::CanonicalRule {
            rule: PURL_CANONICALIZATION_VERSION.to_string()
        }
    );
    assert!(
        correlation.reason.contains(PURL_CANONICALIZATION_VERSION),
        "the reason names the rule: {}",
        correlation.reason
    );

    // The evidence of both sides is the evidence the sources gave: the
    // correlation reads, and never rewrites.
    assert_eq!(correlation.left.value, "pkg:pypi/Django_Util@1.0");
    assert_eq!(
        correlation.left.source_evidence.as_deref(),
        Some("sbom-document-1")
    );
    assert_eq!(correlation.right.value, "pkg:pypi/django-util@1.0");
    assert_eq!(
        correlation.right.source_evidence.as_deref(),
        Some("registry-feed-2")
    );
    // The identities the caller gave are untouched as well.
    assert_eq!(one.value, "pkg:pypi/Django_Util@1.0");
    assert_eq!(other.value, "pkg:pypi/django-util@1.0");
}

/// S11 A name the rule does not read is an explicit unsupported identity:
/// it is never merged, and never a verdict.
#[test]
fn s11_an_unreadable_purl_is_explicit_and_merges_with_nothing() {
    let broken =
        ExternalIdentity::confirmed(IdentityNamespace::Purl, "pkg:maven/g//a@1.2.3", "ev-broken");
    let good =
        ExternalIdentity::confirmed(IdentityNamespace::Purl, "pkg:maven/g/a@1.2.3", "ev-good");

    let correlation = correlate_identities(&broken, &good).expect("the correlation");
    assert!(!correlation.same);
    assert!(!correlation.is_verdict());
    assert_eq!(correlation.confidence, MappingConfidence::Unconfirmed);
    match &correlation.basis {
        CorrelationBasis::UnsupportedIdentity { reasons } => {
            assert_eq!(reasons.len(), 1, "one of the two names is unreadable");
            assert!(
                reasons[0].contains("empty namespace segment"),
                "the reason says what is wrong: {}",
                reasons[0]
            );
        }
        other => panic!("the basis says what happened: {other:?}"),
    }
}

/// S11 The projection is versioned, so a collision is a fact of its rule.
///
/// Two spellings the rule folds into one name collide deterministically and
/// carry the version that folded them; two spellings the rule does not fold
/// stay two names under the same version.
#[test]
fn s11_the_projection_collisions_are_deterministic_and_versioned() {
    let folded = read_purl("pkg:pypi/Django.Util@1.0").expect("the projection");
    let same = read_purl("pkg:pypi/django_util@1.0").expect("the projection");
    assert_eq!(folded.canonical, same.canonical, "PEP 503 folds both into one");
    assert_eq!(folded.rule_version, PURL_CANONICALIZATION_VERSION);
    assert_eq!(same.rule_version, folded.rule_version);

    let npm_upper = read_purl("pkg:npm/Foo@1.0.0").expect("the projection");
    let npm_lower = read_purl("pkg:npm/foo@1.0.0").expect("the projection");
    assert_ne!(
        npm_upper.canonical, npm_lower.canonical,
        "npm keeps the two names apart"
    );
    assert_eq!(npm_upper.rule_version, npm_lower.rule_version);
}

fn inventory_document(dependencies: serde_json::Value) -> String {
    serde_json::json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.7",
        "metadata": {"component": {"bom-ref": "app", "name": "app", "type": "application"}},
        "components": [{"bom-ref": "lib", "name": "lib", "type": "library"}],
        "dependencies": dependencies
    })
    .to_string()
}

#[test]
fn native_inventory_preserves_an_explicit_empty_declaration() {
    let document = inventory_document(serde_json::json!([{"ref": "app", "dependsOn": []}]));
    let inventory = read_cyclonedx_17(&document).expect("the document is read");
    let declaration = inventory
        .dependencies
        .iter()
        .find(|dependency| dependency.reference == "app")
        .map(|dependency| dependency.depends_on.as_slice());
    assert_eq!(declaration, Some([].as_slice()));
}

#[test]
fn native_inventory_keeps_the_legacy_first_nonempty_dependency_list() {
    for declarations in [
        serde_json::json!([{"ref": "app", "dependsOn": []}, {"ref": "app", "dependsOn": ["lib"]}]),
        serde_json::json!([{"ref": "app", "dependsOn": ["lib"]}, {"ref": "app", "dependsOn": []}]),
        serde_json::json!([{"ref": "app", "dependsOn": ["lib"]}, {"ref": "app", "dependsOn": ["other"]}]),
    ] {
        let inventory =
            read_cyclonedx_17(&inventory_document(declarations)).expect("the document is read");
        assert_eq!(inventory.dependencies_of("app"), vec!["lib".to_string()]);
        assert_eq!(
            inventory.transitive_dependencies("app"),
            vec!["lib".to_string()]
        );
    }
}

#[test]
fn native_inventory_query_distinguishes_empty_present_and_absent_declarations() {
    let inventory = read_cyclonedx_17(&inventory_document(serde_json::json!([
        {"ref": "app", "dependsOn": ["lib"]},
        {"ref": "lib", "dependsOn": []}
    ])))
    .expect("explicit declarations are read");
    assert_eq!(
        inventory.dependency_declaration("app"),
        Some(["lib".to_string()].as_slice())
    );
    assert_eq!(inventory.dependency_declaration("lib"), Some([].as_slice()));
    assert_eq!(inventory.dependency_declaration("absent"), None);
    assert_eq!(inventory.dependency_declaration(""), None);

    for declarations in [serde_json::json!([]), serde_json::json!([{"ref": "app"}])] {
        let inventory =
            read_cyclonedx_17(&inventory_document(declarations)).expect("absence is unknown");
        assert_eq!(inventory.dependency_declaration("app"), None);
        assert!(inventory.dependencies.is_empty());
    }
    let mut document: serde_json::Value =
        serde_json::from_str(&inventory_document(serde_json::json!([]))).unwrap();
    document.as_object_mut().unwrap().remove("dependencies");
    let inventory =
        read_cyclonedx_17(&document.to_string()).expect("an absent dependency section is unknown");
    assert_eq!(inventory.dependency_declaration("app"), None);
}

#[test]
fn native_inventory_rejects_uninterpretable_declarations_instead_of_claiming_empty() {
    use hodei_evidence::standards::inventory::InventoryError;

    for declaration in [
        serde_json::json!({"dependsOn": []}),
        serde_json::json!({"ref": null, "dependsOn": []}),
        serde_json::json!({"ref": "", "dependsOn": []}),
        serde_json::json!({"ref": 42, "dependsOn": []}),
        serde_json::json!({"ref": "app", "dependsOn": null}),
        serde_json::json!({"ref": "app", "dependsOn": "lib"}),
        serde_json::json!({"ref": "app", "dependsOn": {}}),
        serde_json::json!({"ref": "app", "dependsOn": [42]}),
        serde_json::json!({"ref": "app", "dependsOn": ["lib", 42]}),
        serde_json::json!({"ref": "app", "dependsOn": [""]}),
        serde_json::json!(42),
    ] {
        let result = read_cyclonedx_17(&inventory_document(serde_json::json!([declaration])));
        assert_eq!(result, Err(InventoryError::InvalidDependencyDeclaration));
    }
    for declarations in [
        serde_json::json!(null),
        serde_json::json!({}),
        serde_json::json!("app"),
    ] {
        assert_eq!(
            read_cyclonedx_17(&inventory_document(declarations)),
            Err(InventoryError::InvalidDependencyDeclaration)
        );
    }
}

#[test]
fn native_inventory_duplicate_explicit_declarations_are_ambiguous_without_merging() {
    for declarations in [
        serde_json::json!([{"ref": "app", "dependsOn": []}, {"ref": "app", "dependsOn": ["lib"]}]),
        serde_json::json!([{"ref": "app", "dependsOn": ["lib"]}, {"ref": "app", "dependsOn": []}]),
        serde_json::json!([{"ref": "app", "dependsOn": []}, {"ref": "app", "dependsOn": []}]),
        serde_json::json!([{"ref": "app", "dependsOn": ["lib"]}, {"ref": "app", "dependsOn": ["other"]}]),
        serde_json::json!([{"ref": "app", "dependsOn": ["lib"]}, {"ref": "app", "dependsOn": ["lib"]}]),
    ] {
        let inventory = read_cyclonedx_17(&inventory_document(declarations.clone()))
            .expect("explicit duplicates stay readable");
        assert_eq!(inventory.dependencies.len(), 2);
        assert_eq!(inventory.dependency_declaration("app"), None);
        let json = serde_json::to_value(&inventory).expect("native facts serialize");
        assert_eq!(json["dependencies"].as_array().unwrap().len(), 2);
        let restored: hodei_evidence::domain::standards::sbom::Sbom =
            serde_json::from_value(json).unwrap();
        assert_eq!(restored, inventory);
        assert_eq!(restored.dependency_declaration("app"), None);
    }
}

#[test]
fn native_inventory_duplicate_unknown_rows_cannot_make_a_declaration_unique() {
    use hodei_evidence::standards::inventory::InventoryError;

    for declarations in [
        serde_json::json!([{"ref": "app"}, {"ref": "app", "dependsOn": []}]),
        serde_json::json!([{"ref": "app", "dependsOn": []}, {"ref": "app"}]),
        serde_json::json!([{"ref": "app"}, {"ref": "app", "dependsOn": ["lib"]}]),
        serde_json::json!([{"ref": "app", "dependsOn": ["lib"]}, {"ref": "app"}]),
        serde_json::json!([{"ref": "app"}, {"ref": "app"}]),
    ] {
        assert_eq!(
            read_cyclonedx_17(&inventory_document(declarations)),
            Err(InventoryError::InvalidDependencyDeclaration)
        );
    }
}

#[test]
fn native_inventory_versioned_json_roundtrip_preserves_declarations_and_source() {
    let document = inventory_document(serde_json::json!([{"ref": "app", "dependsOn": []}]));
    let inventory = read_cyclonedx_17(&document).unwrap();
    let json = serde_json::to_value(&inventory).unwrap();
    assert_eq!(json["normalizer_version"], "2.0.0");
    assert_eq!(
        json["dependencies"],
        serde_json::json!([{"reference": "app", "depends_on": []}])
    );
    let restored: hodei_evidence::domain::standards::sbom::Sbom =
        serde_json::from_value(json).unwrap();
    assert_eq!(restored, inventory);
    assert_eq!(restored.dependency_declaration("app"), Some([].as_slice()));
    assert_eq!(
        restored.source_digest,
        hodei_evidence::ContentDigest::of_bytes(document.as_bytes())
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&document).unwrap()["specVersion"],
        "1.7"
    );
    assert_eq!(restored.format.format_version(), "1.7");

    let mut unsupported: serde_json::Value = serde_json::from_str(&document).unwrap();
    unsupported["specVersion"] = serde_json::json!("1.5");
    assert!(
        matches!(read_cyclonedx_17(&unsupported.to_string()), Err(hodei_evidence::standards::inventory::InventoryError::UnsupportedVersion { found, expected }) if found == "1.5" && expected == "1.7")
    );
    assert_eq!(unsupported["specVersion"], "1.5");
}

#[test]
fn native_inventory_legacy_normalized_absence_remains_unknown() {
    let inventory = read_cyclonedx_17(&inventory_document(serde_json::json!([]))).unwrap();
    let mut legacy_json = serde_json::to_value(&inventory).unwrap();
    legacy_json["normalizer_version"] = serde_json::json!("1.0.0");
    let original = legacy_json.clone();
    let legacy: hodei_evidence::domain::standards::sbom::Sbom =
        serde_json::from_value(legacy_json).unwrap();
    assert_eq!(legacy.dependency_declaration("app"), None);
    assert!(legacy.dependencies_of("app").is_empty());
    assert_eq!(serde_json::to_value(&legacy).unwrap(), original);
}

#[test]
fn native_inventory_keeps_declarations_without_component_references() {
    let document = serde_json::json!({
        "bomFormat": "CycloneDX", "specVersion": "1.7",
        "metadata": {"component": {"name": "app", "type": "application"}},
        "dependencies": [{"ref": "app", "dependsOn": ["lib"]}]
    });
    let inventory = read_cyclonedx_17(&document.to_string()).unwrap();
    assert!(
        inventory
            .components
            .iter()
            .all(|component| component.reference.is_empty())
    );
    assert_eq!(
        inventory.dependency_declaration("app"),
        Some(["lib".to_string()].as_slice())
    );
    assert_eq!(inventory.dependencies_of("app"), vec!["lib".to_string()]);
}

/// The pre-authentication encoding is the one DSSE defines.
///
/// The test spells it out so that a change in the encoding cannot pass
/// unnoticed: a signature over something else is not the same signature.
#[test]
fn the_pae_is_the_one_dsse_defines() {
    let encoded = pae("application/vnd.in-toto+json", b"payload");
    let expected = b"DSSEv1 28 application/vnd.in-toto+json 7 payload";
    assert_eq!(encoded, expected.to_vec());
}
