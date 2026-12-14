//! The investigation report: what the model said, put in a form
//! that can be consumed without mistaking plausible text for
//! an objective check.
//!
//! The finding classes are DISTINCT and remain so in the report:
//! what the **deterministic verifier** checked against the current
//! evidence is a `VerifiedFact`; what the model said with a citation that
//! resolves is, at most, an `EvidenceBackedClaim`; and an inference,
//! an uncertainty or a recommendation are each their own class,
//! with their origin and their limits.
//!
//! # What is deterministic here
//!
//! The verifier does NOT read text with fuzzy judgement: it extracts from the
//! statement the canonical relations it asserts -- two HRNs and a
//! relation word between them -- and compares them against the read-set's STAMPS,
//! which are the relations the world really has.
//! Absence from the read-set alone is not evidence that a relation does not
//! exist. A contradiction requires explicit evidence or a proven closed scope.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::claim::{AIClaim, ClaimKind};
use crate::read_set::{ReadKind, ReadSet};
use crate::scope::{Coverage, RetrievalScope};
use kernel::Hrn;

/// The version of the report contract.
pub const REPORT_SCHEMA_VERSION: &str = "1";

/// The class of finding. The classes are not mixed: a model text
/// with a resolvable citation is NOT a verified fact, and an inference is NOT
/// a fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    /// The deterministic verifier checked it against the current
    /// evidence. ONLY the verifier grants it.
    VerifiedFact,
    /// The model said it and its citation resolves. Nobody has checked the
    /// statement.
    EvidenceBackedClaim,
    /// An inference by the model: declared as such, with its limits.
    Inference,
    /// A declared uncertainty: what is not known is said not to be
    /// known.
    Uncertainty,
    /// A recommendation: NOBODY executed it, and it does not change the trust
    /// state.
    Recommendation,
}

/// The verification state of a finding.
///
/// The name in the served contract distinguishes itself from the other
/// verification status of the same document, the one of the accepted
/// evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[schema(as = InvestigationVerificationStatus)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    /// The deterministic verifier checked it.
    Verified,
    /// The citation resolves, but nobody has checked the statement.
    Unverified,
    /// The world's evidence CONTRADICTS the statement.
    Contradicted,
    /// It could not be checked: what would be needed is not there.
    Unverifiable,
}

/// A finding of the report.
///
/// The name in the served contract distinguishes itself from the other
/// finding of the same document, the one of the integrity scrub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[schema(as = InvestigationFinding)]
pub struct Finding {
    /// The class of the finding.
    pub kind: FindingKind,
    /// The statement, as stated by whoever said it.
    pub statement: String,
    /// The evidence that is cited.
    pub citations: Vec<String>,
    /// The verification state.
    pub status: VerificationStatus,
    /// What the state rests on: the origin and the limits of the finding.
    pub basis: String,
}

/// The report of an investigation.
///
/// It is serializable and VERSIONED: a consumer knows which contract
/// it is reading. It includes the finding types, the cited evidence,
/// the read-set with its versions and the coverage -- and it does NOT invent
/// authoritative decisions: the report describes, it does not decide.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct InvestigationReport {
    /// The version of the contract.
    pub schema_version: String,
    /// The subject that was investigated.
    pub subject: String,
    /// The findings, in the order of the claims that produced them.
    pub findings: Vec<Finding>,
    /// How much of what exists was handed to the model.
    pub coverage: Coverage,
    /// The manifest of the reads, with their versions.
    pub read_set: ReadSet,
}

/// The deterministic verifier of statements.
///
/// It extracts from the statement the canonical relations it asserts -- two HRNs
/// and a relation word between them -- and compares them against the
/// read-set's stamps. It is a pure function: the same stamps and the
/// same statement give the same verdict, always.
pub fn verify_statement(
    statement: &str,
    citations: &[String],
    read_set: &ReadSet,
) -> VerificationStatus {
    verify_statement_with_coverage(
        statement,
        citations,
        read_set,
        Coverage::Partial { omitted: 0 },
        &[],
        &[],
    )
}

/// Verifies a statement against explicit negative evidence and closed predicates.
///
/// Negative identities use the same `predicate|from|to` format as relation
/// stamps. Closed predicates use `predicate|from` and must be established by
/// the caller for the authorized scope; complete retrieval alone is not proof.
/// Neither list may contain evidence outside the authorized retrieval scope.
/// Without a retrieval scope, negative evidence and closed predicates cannot
/// establish a contradiction. Use [`verify_statement_in_scope`] for that.
pub fn verify_statement_with_coverage(
    statement: &str,
    citations: &[String],
    read_set: &ReadSet,
    coverage: Coverage,
    negative_relations: &[String],
    closed_predicates: &[String],
) -> VerificationStatus {
    verify_scoped(
        statement,
        citations,
        read_set,
        coverage,
        negative_relations,
        closed_predicates,
        None,
    )
}

/// Verifies a canonical assertion within the authorized retrieval scope.
/// Closed predicates apply only to outgoing relations of the scoped subject;
/// both endpoints must belong to its account and fit in its depth. The caller
/// must establish the provenance of negative evidence and closure proofs.
pub fn verify_statement_in_scope(
    statement: &str,
    citations: &[String],
    read_set: &ReadSet,
    coverage: Coverage,
    negative_relations: &[String],
    closed_predicates: &[String],
    scope: &RetrievalScope,
) -> VerificationStatus {
    verify_scoped(
        statement,
        citations,
        read_set,
        coverage,
        negative_relations,
        closed_predicates,
        Some(scope),
    )
}

fn verify_scoped(
    statement: &str,
    citations: &[String],
    read_set: &ReadSet,
    coverage: Coverage,
    negative_relations: &[String],
    closed_predicates: &[String],
    scope: Option<&RetrievalScope>,
) -> VerificationStatus {
    // The citations have to be evidence from the manifest: a citation that
    // is not in the read-set cannot be checked.
    let citations_resolve = citations.iter().all(|citation| {
        read_set
            .stamps
            .iter()
            .any(|stamp| stamp.kind == ReadKind::Evidence && stamp.resource == *citation)
    });
    if !citations_resolve {
        return VerificationStatus::Unverifiable;
    }

    // The canonical relations the statement asserts.
    let asserted = the_asserted_relations(statement);
    if asserted.is_empty() {
        // A known predicate cannot be extracted: the citation resolves,
        // but nobody has checked the statement.
        return VerificationStatus::Unverified;
    }

    if !are_canonical_positives(statement, &asserted) {
        return VerificationStatus::Unverifiable;
    }

    let mut statuses = Vec::new();
    for (relation, from, to) in asserted {
        let in_account = scope.is_some_and(|scope| {
            let Some(from) = Hrn::from_string(&from) else {
                return false;
            };
            let Some(to) = Hrn::from_string(&to) else {
                return false;
            };
            !scope.crosses_accounts()
                && scope.max_depth > 0
                && scope.max_nodes > 0
                && scope.budget.max_relations > 0
                && from.account_id() == scope.the_account()
                && to.account_id() == scope.the_account()
        });
        // A positive statement is checked against the manifest of what the
        // authorized retrieval READ: any relation the retrieval delivered is
        // inside the scope, not only the ones whose ends touch the subject.
        // The subject-anchored check stays where it belongs: on the
        // caller-provided negative evidence and closed predicates, the lists
        // that do not come from the retrieval and that only may contradict a
        // relation of the scoped subject.
        if scope.is_some() && !in_account {
            return VerificationStatus::Unverifiable;
        }
        let within_scope = in_account
            && scope.is_some_and(|scope| {
                from == scope.subject.to_string() || to == scope.subject.to_string()
            });
        let identity = format!("{relation}|{from}|{to}");
        let known = read_set
            .stamps
            .iter()
            .any(|stamp| stamp.kind == ReadKind::Relation && stamp.resource == identity);
        let negative = within_scope && negative_relations.contains(&identity);
        let closed = within_scope
            && scope.is_some_and(|scope| from == scope.subject.to_string())
            && coverage == Coverage::Complete
            && closed_predicates.contains(&format!("{relation}|{from}"));
        if negative || (!known && closed) {
            statuses.push(VerificationStatus::Contradicted);
        } else if known {
            statuses.push(VerificationStatus::Verified);
        } else {
            statuses.push(VerificationStatus::Unverifiable);
        }
    }
    if statuses.contains(&VerificationStatus::Contradicted) {
        VerificationStatus::Contradicted
    } else if statuses.contains(&VerificationStatus::Unverifiable) {
        VerificationStatus::Unverifiable
    } else {
        VerificationStatus::Verified
    }
}

// Only an entire, affirmative relation can be verified; qualifiers and
// natural-language negation cannot be interpreted safely by token matching.
fn are_canonical_positives(statement: &str, assertions: &[(String, String, String)]) -> bool {
    let normalized = statement
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    // A question asks whether a relation holds; it does not assert it.
    let clauses: Vec<_> = normalized.split(" and ").collect();
    let matches = |clause: &str, (relation, from, to): &(String, String, String)| {
        let phrases: &[&str] = match relation.as_str() {
            "depends_on" => &["depends on", "depends", "depends_on"],
            "contains" => &["contains"],
            "affected_by" => &["affected by", "affected_by"],
            "deployed_as" => &["deployed as", "deployed_as"],
            _ => return false,
        };
        phrases.iter().any(|phrase| {
            clause == format!("{} {phrase} {}", from.to_lowercase(), to.to_lowercase())
        })
    };
    clauses.iter().all(|clause| {
        assertions
            .iter()
            .any(|assertion| matches(clause, assertion))
    }) && assertions
        .iter()
        .all(|assertion| clauses.iter().any(|clause| matches(clause, assertion)))
}

/// The canonical relations a statement asserts: two HRNs and a
/// relation word between them. Extraction is by fixed
/// patterns, not by fuzzy judgement.
fn the_asserted_relations(statement: &str) -> Vec<(String, String, String)> {
    let hrns = the_hrn_substrings(statement);
    let lowered = statement.to_lowercase();
    // The two writings of each relation: the one the **graph** writes
    // (`depends_on`) and the one a **model** writes (`depends on`). Both
    // are the same relation, and the manifest keeps the identity with the
    // first: without both, a relation the world truly has
    // --"deployed_as", "affected_by"-- came out as unchecked, which is
    // a way of lying by omission.
    let words = [
        ("depends on", "depends_on"),
        ("depends", "depends_on"),
        ("depends_on", "depends_on"),
        ("contains", "contains"),
        ("affected by", "affected_by"),
        ("affected_by", "affected_by"),
        ("deployed as", "deployed_as"),
        ("deployed_as", "deployed_as"),
    ];

    let mut asserted = Vec::new();
    // Word boundaries, not byte ones: a statement may carry
    // accents --a model writes it-- and a cut in the middle of a character
    // is a panic, not a relation.
    for (word_index, _) in lowered.char_indices() {
        for (phrase, relation) in words {
            if lowered[word_index..].starts_with(phrase) {
                // The two HRNs surrounding the word, in the order in which
                // they appear.
                let before = &lowered[..word_index];
                let after = &lowered[word_index + phrase.len()..];
                let from = the_last_hrn_before(before, &hrns);
                let to = the_first_hrn_after(after, &hrns);
                if let (Some(from), Some(to)) = (from, to) {
                    let asserted_relation = (relation.to_string(), from, to);
                    // The same relation counted twice --"depends" and
                    // "depends_on" look alike-- is ONE relation.
                    if !asserted.contains(&asserted_relation) {
                        asserted.push(asserted_relation);
                    }
                }
            }
        }
    }
    asserted
}

/// The HRNs that appear in a text, as canonical strings.
fn the_hrn_substrings(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let bytes = text.as_bytes();
    let mut index = 0;
    while index + 4 <= bytes.len() {
        if &bytes[index..index + 4] == b"hrn:" {
            let mut end = index + 4;
            while end < bytes.len() {
                let byte = bytes[end];
                if byte.is_ascii_alphanumeric()
                    || byte == b':'
                    || byte == b'.'
                    || byte == b'-'
                    || byte == b'_'
                    || byte == b'/'
                {
                    end += 1;
                } else {
                    break;
                }
            }
            found.push(text[index..end].to_string());
            index = end;
        } else {
            index += 1;
        }
    }
    found
}

fn the_last_hrn_before(before: &str, hrns: &[String]) -> Option<String> {
    let nearest = the_hrn_substrings(before).pop()?;
    hrns.iter()
        .find(|hrn| hrn.eq_ignore_ascii_case(&nearest))
        .cloned()
}

fn the_first_hrn_after(after: &str, hrns: &[String]) -> Option<String> {
    let nearest = the_hrn_substrings(after).into_iter().next()?;
    hrns.iter()
        .find(|hrn| hrn.eq_ignore_ascii_case(&nearest))
        .cloned()
}

/// The class of finding that corresponds to a claim, given its verification
/// state.
fn the_finding_kind(kind: ClaimKind, status: VerificationStatus) -> FindingKind {
    match kind {
        ClaimKind::Fact => {
            if status == VerificationStatus::Verified {
                FindingKind::VerifiedFact
            } else {
                // Model text with a resolvable citation is NOT a verified
                // fact, and a contradiction even less so.
                FindingKind::EvidenceBackedClaim
            }
        }
        ClaimKind::Inference => FindingKind::Inference,
        ClaimKind::Unknown => FindingKind::Uncertainty,
        ClaimKind::Recommendation => FindingKind::Recommendation,
    }
}

/// What the finding's state rests on: the origin and the limits.
fn the_basis(kind: ClaimKind, status: VerificationStatus) -> String {
    match status {
        VerificationStatus::Verified => {
            "the deterministic verifier checked the asserted relations against the read-set \
             stamps"
                .to_string()
        }
        VerificationStatus::Unverified => match kind {
            ClaimKind::Fact => {
                "the citation resolves, but the statement asserts no relation the verifier \
                 knows how to check"
                    .to_string()
            }
            _ => "declared by the model; not a fact to verify".to_string(),
        },
        VerificationStatus::Contradicted => {
            "the statement asserts relations the world does not have: the evidence cited is \
             genuine and it contradicts the model"
                .to_string()
        }
        VerificationStatus::Unverifiable => {
            "the available evidence or its coverage is insufficient to verify the statement"
                .to_string()
        }
    }
}

/// Builds the report of an investigation.
///
/// The ALREADY VALIDATED claims enter here: the report describes what the
/// model said and what the verifier could check, and does NOT invent
/// authoritative decisions. The same claims, the same read-set and the
/// same coverage give the SAME report.
pub fn build_report(
    subject: &Hrn,
    claims: &[AIClaim],
    read_set: &ReadSet,
    coverage: Coverage,
) -> InvestigationReport {
    build_report_with_scope(subject, claims, read_set, coverage, None)
}

/// Builds a report using the original authorized scope for verification.
pub fn build_scoped_report(
    scope: &RetrievalScope,
    claims: &[AIClaim],
    read_set: &ReadSet,
    coverage: Coverage,
) -> InvestigationReport {
    build_report_with_scope(&scope.subject, claims, read_set, coverage, Some(scope))
}

fn build_report_with_scope(
    subject: &Hrn,
    claims: &[AIClaim],
    read_set: &ReadSet,
    coverage: Coverage,
    scope: Option<&RetrievalScope>,
) -> InvestigationReport {
    let findings = claims
        .iter()
        .map(|claim| {
            let status = verify_scoped(
                &claim.statement,
                &claim.citations,
                read_set,
                coverage,
                &[],
                &[],
                scope,
            );
            Finding {
                kind: the_finding_kind(claim.kind, status),
                statement: claim.statement.clone(),
                citations: claim.citations.clone(),
                status,
                basis: the_basis(claim.kind, status),
            }
        })
        .collect();

    InvestigationReport {
        schema_version: REPORT_SCHEMA_VERSION.to_string(),
        subject: subject.to_string(),
        findings,
        coverage,
        read_set: read_set.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::{AIClaim, ClaimKind};

    fn claim(statement: &str, kind: ClaimKind, citations: &[&str]) -> AIClaim {
        AIClaim::new(
            statement,
            kind,
            citations.iter().map(|one| one.to_string()).collect(),
        )
    }

    fn the_world() -> ReadSet {
        let mut read_set = ReadSet::empty();
        read_set.generation("graph", 12);
        read_set.read(crate::read_set::ReadStamp::evidence("evd-1", "sha256:aaa"));
        read_set.read(crate::read_set::ReadStamp::relation(
            "depends_on|hrn:hodei:artifacts:eu-west-1:acme:Artifact/app",
            "evd-1",
        ));
        // The relation the world has: app depends on lib-v1.
        read_set.read(crate::read_set::ReadStamp::relation(
            "depends_on|hrn:hodei:artifacts:eu-west-1:acme:Artifact/app|hrn:hodei:artifacts:eu-west-1:acme:Component/lib-v1",
            "evd-1",
        ));
        read_set
    }

    /// AC1: the statement the world CONFIRMS, with a citation that resolves,
    /// is a VerifiedFact -- and ONLY the verifier grants it.
    #[test]
    fn a_statement_the_world_confirms_is_a_verified_fact() {
        let world = the_world();
        let claim = claim(
            "hrn:hodei:artifacts:eu-west-1:acme:Artifact/app depends on \
             hrn:hodei:artifacts:eu-west-1:acme:Component/lib-v1",
            ClaimKind::Fact,
            &["evd-1"],
        );
        let report = build_report(&subject(), &[claim], &world, Coverage::Complete);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].kind, FindingKind::VerifiedFact);
        assert_eq!(report.findings[0].status, VerificationStatus::Verified);
    }

    /// An authentic citation and a different target do not prove absence.
    #[test]
    fn a_genuine_citation_does_not_prove_a_different_target_absent() {
        let world = the_world();
        // The model says lib-v2; the world has lib-v1. The citation is
        // authentic and resolves.
        let claim = claim(
            "hrn:hodei:artifacts:eu-west-1:acme:Artifact/app depends on \
             hrn:hodei:artifacts:eu-west-1:acme:Component/lib-v2",
            ClaimKind::Fact,
            &["evd-1"],
        );
        let report = build_report(&subject(), &[claim], &world, Coverage::Complete);
        assert_eq!(report.findings[0].kind, FindingKind::EvidenceBackedClaim);
        assert_eq!(report.findings[0].status, VerificationStatus::Unverifiable);
    }

    /// A fact without verifiable support (a citation that does not resolve) fails
    /// closed: Unverifiable, never Verified.
    #[test]
    fn an_unresolvable_citation_is_unverifiable_not_verified() {
        let world = the_world();
        let claim = claim("the artefact is fine", ClaimKind::Fact, &["evd-unknown"]);
        let report = build_report(&subject(), &[claim], &world, Coverage::Complete);
        assert_eq!(report.findings[0].status, VerificationStatus::Unverifiable);
        assert_eq!(report.findings[0].kind, FindingKind::EvidenceBackedClaim);
    }

    /// The classes are NOT mixed: an inference is an inference, an
    /// uncertainty is an uncertainty, a recommendation is a
    /// recommendation -- with their origin and their limits.
    #[test]
    fn the_classes_stay_distinct_with_their_limits() {
        let world = the_world();
        let claims = vec![
            claim(
                "the deployment is therefore exposed",
                ClaimKind::Inference,
                &["evd-1"],
            ),
            claim("we do not know the reachability", ClaimKind::Unknown, &[]),
            claim("upgrade the component", ClaimKind::Recommendation, &[]),
        ];
        let report = build_report(&subject(), &claims, &world, Coverage::Complete);
        assert_eq!(report.findings[0].kind, FindingKind::Inference);
        assert_eq!(report.findings[1].kind, FindingKind::Uncertainty);
        assert_eq!(report.findings[2].kind, FindingKind::Recommendation);
        for finding in &report.findings {
            assert!(
                !finding.basis.is_empty(),
                "cada finding dice su origen y sus limites"
            );
        }
    }

    /// AC2 + AC3: the report is serializable, versioned and carries the
    /// read-set with its versions.
    #[test]
    fn the_report_is_versioned_and_serializable() {
        let world = the_world();
        let claim = claim(
            "hrn:hodei:artifacts:eu-west-1:acme:Artifact/app depends on \
             hrn:hodei:artifacts:eu-west-1:acme:Component/lib-v1",
            ClaimKind::Fact,
            &["evd-1"],
        );
        let report = build_report(&subject(), &[claim], &world, Coverage::Complete);
        assert_eq!(report.schema_version, REPORT_SCHEMA_VERSION);
        assert_eq!(report.subject, subject().to_string());
        assert_eq!(report.coverage, Coverage::Complete);
        assert_eq!(report.read_set.fingerprint(), world.fingerprint());
        let json = serde_json::to_string(&report).expect("el informe serializa");
        assert!(json.contains("\"schema_version\":\"1\""), "{json}");
        assert!(
            serde_json::from_str::<InvestigationReport>(&json).is_ok(),
            "el informe deserializa con su version"
        );
    }

    /// The replay: the same claims and the same read-set give the SAME
    /// report, with no clocks or accidental ordering.
    #[test]
    fn the_same_claims_and_world_give_the_same_report() {
        let world = the_world();
        let claims = vec![claim(
            "hrn:hodei:artifacts:eu-west-1:acme:Artifact/app depends on \
             hrn:hodei:artifacts:eu-west-1:acme:Component/lib-v1",
            ClaimKind::Fact,
            &["evd-1"],
        )];
        let first = build_report(&subject(), &claims, &world, Coverage::Complete);
        let second = build_report(&subject(), &claims, &world, Coverage::Complete);
        assert_eq!(first, second);
    }

    #[test]
    fn absence_needs_explicit_negative_or_complete_closed_predicate() {
        let world = the_world();
        let from = "hrn:hodei:artifacts:eu-west-1:acme:Artifact/app";
        let to = "hrn:hodei:artifacts:eu-west-1:acme:Component/lib-v2";
        let statement = format!("{from} depends on {to}");
        let citations = vec!["evd-1".to_string()];
        let closed = vec![format!("depends_on|{from}")];
        let negative = vec![format!("depends_on|{from}|{to}")];
        let scope = RetrievalScope::new(subject(), subject());
        let check = |coverage, negatives: &[String], predicates: &[String]| {
            verify_statement_in_scope(
                &statement, &citations, &world, coverage, negatives, predicates, &scope,
            )
        };
        assert_eq!(
            check(Coverage::Complete, &[], &[]),
            VerificationStatus::Unverifiable
        );
        assert_eq!(
            check(Coverage::Partial { omitted: 1 }, &[], &closed),
            VerificationStatus::Unverifiable
        );
        assert_eq!(
            check(Coverage::Complete, &[], &closed),
            VerificationStatus::Contradicted
        );
        assert_eq!(
            check(Coverage::Partial { omitted: 1 }, &negative, &[]),
            VerificationStatus::Contradicted
        );
        assert_eq!(
            verify_statement_with_coverage(
                &statement,
                &["unknown".into()],
                &world,
                Coverage::Complete,
                &negative,
                &closed
            ),
            VerificationStatus::Unverifiable
        );
    }

    #[test]
    fn prefix_hrns_are_selected_as_complete_tokens() {
        let from = "hrn:hodei:artifacts:eu-west-1:acme:Artifact/app";
        let to = "hrn:hodei:artifacts:eu-west-1:acme:Artifact/a";
        let mut world = ReadSet::empty();
        world.read(crate::read_set::ReadStamp::evidence("evd-1", "sha256:aaa"));
        world.read(crate::read_set::ReadStamp::relation(
            format!("contains|{from}|{to}"),
            "evd-1",
        ));
        assert_eq!(
            verify_statement(&format!("{from} contains {to}"), &["evd-1".into()], &world),
            VerificationStatus::Verified
        );
        assert_eq!(
            verify_statement(&format!("{to} contains {from}"), &["evd-1".into()], &world),
            VerificationStatus::Unverifiable
        );
    }

    #[test]
    fn closure_and_negative_evidence_do_not_escape_scope() {
        let world = the_world();
        let from = "hrn:hodei:artifacts:eu-west-1:acme:Artifact/app";
        let to = "hrn:hodei:artifacts:eu-west-1:acme:Component/lib-v2";
        let foreign = "hrn:hodei:artifacts:eu-west-1:other:Component/secret";
        let other = "hrn:hodei:artifacts:eu-west-1:acme:Artifact/other";
        let cites = vec!["evd-1".into()];
        let scope = RetrievalScope::new(subject(), subject());
        let evaluate = |scope: &RetrievalScope, from: &str, to: &str| {
            verify_statement_in_scope(
                &format!("{from} depends on {to}"),
                &cites,
                &world,
                Coverage::Complete,
                &[format!("depends_on|{from}|{to}")],
                &[format!("depends_on|{from}")],
                scope,
            )
        };
        assert_eq!(evaluate(&scope, from, to), VerificationStatus::Contradicted);
        assert_eq!(
            evaluate(&scope, from, foreign),
            VerificationStatus::Unverifiable
        );
        assert_eq!(
            evaluate(&scope, other, to),
            VerificationStatus::Unverifiable
        );
        let mut shallow = scope.clone();
        shallow.max_depth = 0;
        assert_eq!(
            evaluate(&shallow, from, to),
            VerificationStatus::Unverifiable
        );
        assert_eq!(
            verify_statement_with_coverage(
                &format!("{from} depends on {to}"),
                &cites,
                &world,
                Coverage::Complete,
                &[format!("depends_on|{from}|{to}")],
                &[format!("depends_on|{from}")]
            ),
            VerificationStatus::Unverifiable
        );
    }

    #[test]
    fn negative_or_qualified_text_never_becomes_a_verified_positive() {
        let world = the_world();
        let from = "hrn:hodei:artifacts:eu-west-1:acme:Artifact/app";
        let to = "hrn:hodei:artifacts:eu-west-1:acme:Component/lib-v1";
        let scope = RetrievalScope::new(subject(), subject());
        for statement in [
            format!("{from} no depends on {to}"),
            format!("{from} does not depend on {to}"),
            format!("not {from} depends on {to}"),
            format!("{from} depends on {to} is false"),
        ] {
            let report = build_scoped_report(
                &scope,
                &[claim(&statement, ClaimKind::Fact, &["evd-1"])],
                &world,
                Coverage::Complete,
            );
            assert_ne!(
                report.findings[0].kind,
                FindingKind::VerifiedFact,
                "{statement}"
            );
            assert_ne!(
                report.findings[0].status,
                VerificationStatus::Verified,
                "{statement}"
            );
        }
        assert_eq!(
            verify_statement(
                &format!("{from} depends on {to}"),
                &["evd-1".into()],
                &world
            ),
            VerificationStatus::Verified
        );
        let twice = format!("{from} depends on {to} and {from} depends on {to}");
        assert_eq!(
            verify_statement(&twice, &["evd-1".into()], &world),
            VerificationStatus::Verified
        );
    }

    #[test]
    fn questions_are_neither_verified_nor_contradicted() {
        let world = the_world();
        let from = "hrn:hodei:artifacts:eu-west-1:acme:Artifact/app";
        let known = "hrn:hodei:artifacts:eu-west-1:acme:Component/lib-v1";
        let absent = "hrn:hodei:artifacts:eu-west-1:acme:Component/lib-v2";
        let scope = RetrievalScope::new(subject(), subject());
        let citations = vec!["evd-1".to_string()];
        for to in [known, absent] {
            let negative = vec![format!("depends_on|{from}|{to}")];
            let closed = vec![format!("depends_on|{from}")];
            for question in [
                format!("¿está {from} depends on {to}?"),
                format!("{from} depends on {to}?"),
                format!("Does {from} depends on {to}?"),
            ] {
                assert_eq!(
                    verify_statement_in_scope(
                        &question,
                        &citations,
                        &world,
                        Coverage::Complete,
                        &negative,
                        &closed,
                        &scope
                    ),
                    VerificationStatus::Unverifiable,
                    "{question}"
                );
                let report = build_scoped_report(
                    &scope,
                    &[claim(&question, ClaimKind::Fact, &["evd-1"])],
                    &world,
                    Coverage::Complete,
                );
                assert_ne!(report.findings[0].kind, FindingKind::VerifiedFact);
                assert_ne!(report.findings[0].status, VerificationStatus::Contradicted);
            }
        }
        assert_eq!(
            verify_statement(&format!("{from} depends on {known}"), &citations, &world),
            VerificationStatus::Verified
        );
        assert_eq!(
            verify_statement_in_scope(
                &format!("{from} depends on {absent}"),
                &citations,
                &world,
                Coverage::Complete,
                &[],
                &[format!("depends_on|{from}")],
                &scope
            ),
            VerificationStatus::Contradicted
        );
    }

    /// A positive relation the authorized retrieval read -- its stamp is
    /// in the manifest -- is a verified fact even when neither end is the
    /// scoped subject: the cause of a blocked release is multi-hop. What
    /// stays subject-anchored is the caller's negative evidence and closed
    /// predicates, never the world that was read; and a stamp whose end
    /// belongs to another account stays out of reach.
    #[test]
    fn a_read_relation_beyond_the_subjects_own_ends_is_verified() {
        let from = "hrn:hodei:artifacts:eu-west-1:acme:Component/lib-v1";
        let to = "hrn:hodei:artifacts:eu-west-1:acme:Vulnerability/GHSA-0001";
        let mut world = ReadSet::empty();
        world.generation("graph", 7);
        world.read(crate::read_set::ReadStamp::evidence("evd-2", "sha256:bbb"));
        world.read(crate::read_set::ReadStamp::relation(
            format!("affected_by|{from}|{to}"),
            "evd-2",
        ));
        let scope = RetrievalScope::new(
            Hrn::from_string("hrn:hodei:artifacts:eu-west-1:acme:User/alice").expect("un HRN"),
            subject(),
        );
        let statement = format!("{from} affected_by {to}");
        let citations = vec!["evd-2".to_string()];
        assert_eq!(
            verify_statement_in_scope(
                &statement,
                &citations,
                &world,
                Coverage::Complete,
                &[],
                &[],
                &scope
            ),
            VerificationStatus::Verified
        );
        let report = build_scoped_report(
            &scope,
            &[claim(&statement, ClaimKind::Fact, &["evd-2"])],
            &world,
            Coverage::Complete,
        );
        assert_eq!(report.findings[0].kind, FindingKind::VerifiedFact);

        // A stamp whose end belongs to another account does not verify,
        // even with a genuine citation AND its own stamp in the manifest:
        // the account border holds BEFORE the manifest is consulted, so
        // without the gate this foreign stamp would read as verified.
        let foreign = "hrn:hodei:artifacts:eu-west-1:other:Component/secret";
        let across = format!("{from} affected_by {foreign}");
        world.read(crate::read_set::ReadStamp::relation(
            format!("affected_by|{from}|{foreign}"),
            "evd-2",
        ));
        assert_eq!(
            verify_statement_in_scope(
                &across,
                &citations,
                &world,
                Coverage::Complete,
                &[],
                &[],
                &scope
            ),
            VerificationStatus::Unverifiable
        );
    }

    fn subject() -> Hrn {
        Hrn::from_string("hrn:hodei:artifacts:eu-west-1:acme:Artifact/app").expect("un HRN")
    }
}
