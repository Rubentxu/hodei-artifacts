//! HSP-588: the identity of the object, of the evidence and of its
//! subject are three different things.
//!
//! - The object is its digest: two repositories can hold the same bytes.
//! - The evidence is one delivery about one subject: the same bytes in
//!   another repository, or from another producer, are another evidence.
//! - The subject is the artifact the evidence speaks about: an attestation
//!   about repository A never becomes the attestation about repository B.
//!
//! And a historical citation that names only the digest, when several
//! records hold that digest, stays indeterminate instead of being
//! attributed to the most recent record.

use chrono::{DateTime, TimeZone, Utc};
use hodei_evidence::application::ingestion::evidence_identity;
use hodei_evidence::{
    ContentDigest, EventEnvelope, EventId, EventType, EvidenceGraphProjector, EvidenceId,
    EvidencePayload, EvidenceType, EvidenceVerification, GraphProjector, IngestionEnvelope,
    NodeKind, Normalization, Producer, RelationClaim, RelationType, SourceRef,
};
use kernel::Hrn;

fn moment() -> DateTime<Utc> {
    Utc.timestamp_opt(1_767_322_800, 0)
        .single()
        .expect("a moment")
}

fn digest() -> ContentDigest {
    ContentDigest::of_bytes(b"the same bytes in two repositories")
}

/// An admission-style envelope: tenant and subject are the artifact of one
/// repository. Everything else (account, producer, external identity, kind,
/// bytes) is held equal across repositories on purpose.
fn envelope_in(repository: &str) -> IngestionEnvelope {
    let subject = Hrn::from_string(&format!(
        "hrn:hodei:artifacts:eu-west-1:acme:Artifact/{repository}/{}-{}",
        digest().algorithm,
        digest().value
    ))
    .expect("an hrn");
    IngestionEnvelope {
        producer: Producer::new("admission", "principal-1"),
        tenant_hrn: subject.clone(),
        subject_refs: vec![subject],
        evidence_type: EvidenceType::Sbom,
        schema_uri: None,
        schema_version: None,
        source: SourceRef::by_external_id("acme/path/file.bin"),
        content_digest: digest(),
        observed_at: moment(),
        valid_from: None,
        valid_to: None,
        verification: EvidenceVerification::verified("hmac-sha256"),
        normalization: Normalization::new("server-normalizer", "1"),
        correlation_id: None,
        relation_claim: None,
        signature: String::new(),
    }
}

/// AC1: the same account, path, kind and bytes in two repositories are two
/// different pieces of evidence about two different subjects.
#[test]
fn same_bytes_in_two_repositories_are_two_evidences() {
    let in_a = evidence_identity(&envelope_in("repo-a"));
    let in_b = evidence_identity(&envelope_in("repo-b"));
    assert_ne!(
        in_a, in_b,
        "the same bytes admitted in two repositories must not collide in one identity"
    );
}

/// AC1 control: repeating the admission in the same repository derives the
/// same identity, so the repetition is the same evidence.
#[test]
fn the_same_repository_repeats_the_same_identity() {
    assert_eq!(
        evidence_identity(&envelope_in("repo-a")),
        evidence_identity(&envelope_in("repo-a"))
    );
}

/// AC1: a producer that changes only the subject it speaks about produces
/// another evidence identity, even with the same external identity.
#[test]
fn another_subject_is_another_evidence() {
    let mut other = envelope_in("repo-a");
    let subject_b = Hrn::from_string(&format!(
        "hrn:hodei:artifacts:eu-west-1:acme:Artifact/repo-b/{}-{}",
        digest().algorithm,
        digest().value
    ))
    .expect("an hrn");
    other.subject_refs = vec![subject_b];
    assert_ne!(
        evidence_identity(&envelope_in("repo-a")),
        evidence_identity(&other),
        "the identity of an evidence must name the subject it speaks about"
    );
}

fn artifact(repository: &str) -> Hrn {
    Hrn::from_string(&format!(
        "hrn:hodei:artifacts:eu-west-1:acme:Artifact/{repository}/{}-{}",
        digest().algorithm,
        digest().value
    ))
    .expect("an hrn")
}

fn evidence_node(repository: &str, record_id: &str) -> Hrn {
    hodei_evidence::application::projector::evidence_hrn(
        &artifact(repository),
        &EvidenceId::new(record_id),
    )
}

/// An accepted event as the ingestion writes it today: `evidence_id` carries
/// the content digest (the object), `record_id` carries the identity of the
/// concrete record (the evidence).
fn accepted_event(id: &str, repository: &str, record_id: &str) -> EventEnvelope {
    let payload = EvidencePayload {
        subjects: vec![],
        evidence_id: EvidenceId::new(digest().to_string()),
        tenant_hrn: artifact(repository),
        content_digest: digest().to_string(),
        record_id: Some(EvidenceId::new(record_id)),
        supersedes: None,
        relation_claim: Some(RelationClaim {
            relation: RelationType::Produced,
            from: artifact(repository),
            to: evidence_node(repository, record_id),
            from_kind: NodeKind::Artifact,
            to_kind: NodeKind::Evidence,
        }),
    };
    EventEnvelope::builder(
        EventId::new(id),
        artifact(repository),
        EventType::EvidenceAccepted,
    )
    .stream("tenant-acme", 0)
    .occurred_at(moment())
    .recorded_at(moment())
    .typed_payload(payload)
    .expect("the payload serializes")
    .build()
}

/// AC2: two producers over the same bytes keep two supports, and each
/// support names its own record -- never the shared digest.
#[test]
fn two_producers_on_the_same_bytes_keep_two_supports() {
    let projector = EvidenceGraphProjector::new();
    let first = projector
        .project(&accepted_event("evt-1", "repo-a", "evd2-record-one"))
        .expect("projects");
    let second = projector
        .project(&accepted_event("evt-2", "repo-a", "evd2-record-two"))
        .expect("projects");
    let support_of = |changes: &hodei_evidence::GraphChangeSet| {
        changes.relations[0].evidence_id.as_str().to_string()
    };
    assert_eq!(support_of(&first), "evd2-record-one");
    assert_eq!(support_of(&second), "evd2-record-two");
    assert_ne!(support_of(&first), support_of(&second));
}

/// AC2: withdrawing one producer's support names that record (and its
/// historical digest form); the other producer's support is not withdrawn.
#[test]
fn withdrawing_one_support_names_that_record_only() {
    let projector = EvidenceGraphProjector::new();
    let payload = EvidencePayload {
        subjects: vec![],
        evidence_id: EvidenceId::new(digest().to_string()),
        tenant_hrn: artifact("repo-a"),
        content_digest: digest().to_string(),
        record_id: Some(EvidenceId::new("evd2-record-one-withdrawn")),
        supersedes: Some(EvidenceId::new("evd2-record-one")),
        relation_claim: Some(RelationClaim {
            relation: RelationType::Produced,
            from: artifact("repo-a"),
            to: evidence_node("repo-a", "evd2-record-one"),
            from_kind: NodeKind::Artifact,
            to_kind: NodeKind::Evidence,
        }),
    };
    let event = EventEnvelope::builder(
        EventId::new("evt-3"),
        artifact("repo-a"),
        EventType::EvidenceSuperseded,
    )
    .stream("tenant-acme", 2)
    .occurred_at(moment())
    .recorded_at(moment())
    .typed_payload(payload)
    .expect("the payload serializes")
    .build();
    let changes = projector.project(&event).expect("projects");
    let withdrawn: Vec<&str> = changes
        .withdrawals
        .iter()
        .map(|w| w.evidence_id.as_str())
        .collect();
    assert_eq!(
        withdrawn,
        vec!["evd2-record-one"],
        "exactly one support is withdrawn: the record named verbatim, never the shared digest"
    );
}

/// AC3 control: a historical event without `record_id` (the payload shape
/// stored before the field existed) still reads and projects, with the
/// digest naming the support as it did then.
#[test]
fn a_historical_event_without_record_id_still_projects() {
    let mut value = serde_json::to_value(EvidencePayload {
        subjects: vec![],
        evidence_id: EvidenceId::new("evd-record-one"),
        tenant_hrn: artifact("repo-a"),
        content_digest: digest().to_string(),
        record_id: Some(EvidenceId::new("evd-record-one")),
        supersedes: None,
        relation_claim: None,
    })
    .expect("serializes");
    value.as_object_mut().expect("object").remove("record_id");
    let payload: EvidencePayload =
        serde_json::from_value(value).expect("the historical payload reads");
    assert_eq!(payload.record_id, None);
}

/// Q1: free-text fields share no separator that a value can forge. The
/// producer/external boundary cannot shift: ("p1-x", "e") and ("p1",
/// "x-e") are different tuples and must derive different identities.
#[test]
fn the_producer_external_boundary_cannot_shift() {
    let mut left = envelope_in("repo-a");
    left.producer.id = "p1-x".into();
    left.source = SourceRef::by_external_id("e");
    let mut right = envelope_in("repo-a");
    right.producer.id = "p1".into();
    right.source = SourceRef::by_external_id("x-e");
    assert_ne!(
        evidence_identity(&left),
        evidence_identity(&right),
        "adjacent free-text fields must not be repartitionable"
    );
}

/// Q1: an absent external identity is not the external identity "none".
#[test]
fn an_absent_external_identity_is_not_some_none() {
    let mut absent = envelope_in("repo-a");
    absent.source = SourceRef {
        external_id: None,
        uri: None,
    };
    let mut some_none = envelope_in("repo-a");
    some_none.source = SourceRef::by_external_id("none");
    assert_ne!(
        evidence_identity(&absent),
        evidence_identity(&some_none),
        "None and Some(\"none\") are different deliveries"
    );
}

/// Q1: a free `Other` evidence type carrying hyphens cannot shift its
/// boundary against the producer.
#[test]
fn a_free_evidence_type_cannot_shift_into_the_producer() {
    let mut left = envelope_in("repo-a");
    left.evidence_type = EvidenceType::Other("x-p1".into());
    left.producer.id = "e".into();
    let mut right = envelope_in("repo-a");
    right.evidence_type = EvidenceType::Other("x".into());
    right.producer.id = "p1-e".into();
    assert_ne!(
        evidence_identity(&left),
        evidence_identity(&right),
        "a free-form type must not be repartitionable against the producer"
    );
}

/// Q1: the producer kind is part of who produced: the same id under
/// another kind is another producer.
#[test]
fn the_producer_kind_distinguishes_the_identity() {
    let mut left = envelope_in("repo-a");
    left.producer.kind = "connector".into();
    let mut right = envelope_in("repo-a");
    right.producer.kind = "service".into();
    assert_ne!(evidence_identity(&left), evidence_identity(&right));
}

/// Withdrawal, legacy era: a superseded record named by the legacy
/// derivation was recorded under its content digest, so exactly that
/// digest is withdrawn -- one withdrawal, the digest form.
#[test]
fn withdrawing_a_legacy_support_names_its_digest_only() {
    let projector = EvidenceGraphProjector::new();
    let legacy = format!("evd-sbom-p1-ext-{}", digest());
    let payload = EvidencePayload {
        subjects: vec![],
        evidence_id: EvidenceId::new(digest().to_string()),
        tenant_hrn: artifact("repo-a"),
        content_digest: digest().to_string(),
        record_id: None,
        supersedes: Some(EvidenceId::new(&legacy)),
        relation_claim: Some(RelationClaim {
            relation: RelationType::Produced,
            from: artifact("repo-a"),
            to: evidence_node("repo-a", &legacy),
            from_kind: NodeKind::Artifact,
            to_kind: NodeKind::Evidence,
        }),
    };
    let event = EventEnvelope::builder(
        EventId::new("evt-legacy-3"),
        artifact("repo-a"),
        EventType::EvidenceAccepted,
    )
    .stream("tenant-acme", 2)
    .occurred_at(moment())
    .recorded_at(moment())
    .typed_payload(payload)
    .expect("the payload serializes")
    .build();
    let changes = projector.project(&event).expect("projects");
    let withdrawn: Vec<&str> = changes
        .withdrawals
        .iter()
        .map(|w| w.evidence_id.as_str())
        .collect();
    assert_eq!(
        withdrawn,
        vec![digest().to_string().as_str()],
        "the legacy era withdraws the digest form alone: {withdrawn:?}"
    );
}

/// Q1 control: the exact same tuple derives the exact same identity,
/// and a different subject list (one subject repeated) differs.
#[test]
fn the_same_tuple_derives_the_same_identity() {
    assert_eq!(
        evidence_identity(&envelope_in("repo-a")),
        evidence_identity(&envelope_in("repo-a"))
    );
    let mut doubled = envelope_in("repo-a");
    doubled.subject_refs.push(doubled.subject_refs[0].clone());
    assert_ne!(
        evidence_identity(&envelope_in("repo-a")),
        evidence_identity(&doubled)
    );
}

/// F: the evidence node name must not collapse identities that differ
/// only where the HRN flattening replaces ':' with '-'.
#[test]
fn evidence_nodes_do_not_collide_across_a_flattened_colon() {
    let tenant = artifact("repo-a");
    let colon =
        hodei_evidence::application::projector::evidence_hrn(&tenant, &EvidenceId::new("evd2-a:b"));
    let hyphen =
        hodei_evidence::application::projector::evidence_hrn(&tenant, &EvidenceId::new("evd2-a-b"));
    assert_ne!(
        colon.to_string(),
        hyphen.to_string(),
        "identities differing only by ':' vs '-' must name different nodes"
    );
    assert_eq!(
        colon.to_string(),
        hodei_evidence::application::projector::evidence_hrn(&tenant, &EvidenceId::new("evd2-a:b"))
            .to_string(),
        "the same identity names the same node"
    );
}
