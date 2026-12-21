//! The projection of the events into the graph.
//!
//! The projector is a pure function of the events, and that is the property
//! that makes the graph rebuildable: the rebuild replays the ledger through
//! the same projector and gets the same graph.
//!
//! # Guarantees
//!
//! - P1 The same event always projects the same changes.
//! - P2 An accepted event with a claim projects the two nodes and the
//!   relation, and the relation carries the evidence that supports it.
//! - P3 An event that changes nothing projects nothing: a rejection is
//!   history, not a change.
//! - P4 A relation is identified by its type and its two ends, so the same
//!   relation with more support is one relation.

use chrono::{DateTime, TimeZone, Utc};
use hodei_evidence::{
    EventEnvelope, EventId, EventType, EvidenceGraphProjector, EvidenceId, EvidencePayload,
    GraphProjector, NodeKind, RelationClaim, RelationType,
};
use kernel::Hrn;

fn account() -> Hrn {
    Hrn::from_string("hrn:hodei:artifacts:eu-west-1:acme:Artifact/web-1.0.0").expect("an HRN")
}

fn build() -> Hrn {
    Hrn::from_string("hrn:hodei:artifacts:eu-west-1:acme:Build/web-1.0.0-42").expect("an HRN")
}

fn artifact() -> Hrn {
    Hrn::from_string("hrn:hodei:artifacts:eu-west-1:acme:Artifact/web-1.0.0").expect("an HRN")
}

fn moment() -> DateTime<Utc> {
    Utc.timestamp_opt(1_767_322_800, 0)
        .single()
        .expect("a moment")
}

/// The event of an accepted piece of evidence that claims a relation.
fn accepted_event() -> EventEnvelope {
    let claim = RelationClaim {
        relation: RelationType::Produced,
        from: build(),
        to: artifact(),
        from_kind: NodeKind::Build,
        to_kind: NodeKind::Artifact,
    };
    let payload = EvidencePayload {
        evidence_id: EvidenceId::new("evd-1"),
        tenant_hrn: account(),
        content_digest: "sha256:aa".to_string(),
        record_id: None,
        supersedes: None,
        relation_claim: Some(claim),
    };

    EventEnvelope::builder(
        EventId::new("evt-1"),
        account(),
        EventType::EvidenceAccepted,
    )
    .stream("tenant-acme", 0)
    .occurred_at(moment())
    .recorded_at(moment())
    .typed_payload(payload)
    .expect("the payload serializes")
    .build()
}

/// P1 The same event always projects the same changes.
#[test]
fn p1_the_projection_is_deterministic() {
    let projector = EvidenceGraphProjector::new();
    let event = accepted_event();

    let first = projector.project(&event).expect("the event projects");
    let second = projector.project(&event).expect("the event projects");

    assert_eq!(first, second, "the same event projects the same changes");
    assert!(!first.is_empty(), "the event projects something");
}

/// P2 An accepted event with a claim projects the nodes and the relation.
#[test]
fn p2_an_accepted_event_projects_the_nodes_and_the_relation() {
    let projector = EvidenceGraphProjector::new();
    let changes = projector
        .project(&accepted_event())
        .expect("the event projects");

    // The two nodes of the relation, plus the evidence itself.
    let kinds: Vec<&str> = changes
        .nodes
        .iter()
        .map(|node| node.kind.as_str())
        .collect();
    assert!(
        kinds.contains(&"build") && kinds.contains(&"artifact") && kinds.contains(&"evidence"),
        "the evidence and the two ends of the relation are nodes: {kinds:?}"
    );

    // And the relation, with the evidence that supports it.
    assert_eq!(changes.relations.len(), 1, "one relation is projected");
    let relation = &changes.relations[0];
    assert_eq!(relation.relation, RelationType::Produced);
    assert_eq!(relation.from, build());
    assert_eq!(relation.to, artifact());
    assert_eq!(
        relation.evidence_id,
        EvidenceId::new("evd-1"),
        "the relation says which evidence supports it"
    );
    assert_eq!(
        relation.tenant_hrn,
        account(),
        "the relation belongs to an account"
    );
}

/// P3 An event that changes nothing projects nothing.
#[test]
fn p3_an_event_that_changes_nothing_projects_nothing() {
    let projector = EvidenceGraphProjector::new();

    let rejected = EventEnvelope::builder(
        EventId::new("evt-2"),
        account(),
        EventType::EvidenceRejected,
    )
    .stream("tenant-acme", 1)
    .occurred_at(moment())
    .recorded_at(moment())
    .payload(serde_json::json!({"rejected": true}))
    .build();

    assert!(
        projector
            .project(&rejected)
            .expect("the event projects")
            .is_empty(),
        "a rejection is history, not a change"
    );
}

/// P4 A relation is identified by its type and its two ends.
#[test]
fn p4_a_relation_is_identified_by_its_type_and_its_ends() {
    let projector = EvidenceGraphProjector::new();
    let changes = projector
        .project(&accepted_event())
        .expect("the event projects");
    let relation = &changes.relations[0];

    assert_eq!(
        relation.identity(),
        format!("produced|{}|{}", build(), artifact()),
        "the identity of a relation is its type and its two ends"
    );
}

/// The event of a superseded piece of evidence: the NEW evidence says
/// which one it supersedes, and claims the SAME relation with its own
/// facts.
fn superseded_event() -> EventEnvelope {
    let claim = RelationClaim {
        relation: RelationType::Produced,
        from: build(),
        to: artifact(),
        from_kind: NodeKind::Build,
        to_kind: NodeKind::Artifact,
    };
    let payload = EvidencePayload {
        evidence_id: EvidenceId::new("evd-2"),
        tenant_hrn: account(),
        content_digest: "sha256:bb".to_string(),
        record_id: None,
        supersedes: Some(EvidenceId::new("evd-1")),
        relation_claim: Some(claim),
    };

    EventEnvelope::builder(
        EventId::new("evt-2"),
        account(),
        EventType::EvidenceSuperseded,
    )
    .stream("tenant-acme", 1)
    .occurred_at(moment())
    .recorded_at(moment())
    .typed_payload(payload)
    .expect("the payload serializes")
    .build()
}

/// P5 A superseded event projects the WITHDRAWAL of the support the
/// superseded evidence had on the claimed relation, and it projects
/// NOTHING ELSE: the new evidence's own support was already said by its
/// acceptance.
#[test]
fn p5_a_superseded_event_withdraws_the_support_of_the_superseded_evidence() {
    let projector = EvidenceGraphProjector::new();
    let changes = projector
        .project(&superseded_event())
        .expect("the event projects");

    assert_eq!(
        changes.relations.len(),
        0,
        "the superseded event does not re-assert anything: {:?}",
        changes.relations
    );
    assert_eq!(
        changes.withdrawals.len(),
        1,
        "the superseded event withdraws one support: {:?}",
        changes.withdrawals
    );
    let withdrawal = &changes.withdrawals[0];
    assert_eq!(
        withdrawal.evidence_id,
        EvidenceId::new("evd-1"),
        "the support withdrawn is the SUPERSEDED evidence's, not the new one's"
    );
    assert_eq!(withdrawal.relation, RelationType::Produced);
    assert_eq!(withdrawal.from, build());
    assert_eq!(withdrawal.to, artifact());
    assert_eq!(withdrawal.tenant_hrn, account());
}

/// P6 A superseded event without a claim or without the evidence it
/// supersedes says nothing about the graph: no withdrawal can be said
/// without knowing WHICH support it withdraws.
#[test]
fn p6_a_superseded_event_without_a_claim_projects_nothing() {
    let projector = EvidenceGraphProjector::new();

    // Without a claim: it is not known which support is withdrawn.
    let no_claim = EvidencePayload {
        evidence_id: EvidenceId::new("evd-2"),
        tenant_hrn: account(),
        content_digest: "sha256:bb".to_string(),
        record_id: None,
        supersedes: Some(EvidenceId::new("evd-1")),
        relation_claim: None,
    };
    let event = EventEnvelope::builder(
        EventId::new("evt-3"),
        account(),
        EventType::EvidenceSuperseded,
    )
    .typed_payload(no_claim)
    .expect("the payload serializes")
    .build();
    let changes = projector.project(&event).expect("the event projects");
    assert!(
        changes.is_empty(),
        "without a claim there is no withdrawal: {changes:?}"
    );

    // Without supersedes: there is no previous support to withdraw.
    let no_supersedes = EvidencePayload {
        evidence_id: EvidenceId::new("evd-2"),
        tenant_hrn: account(),
        content_digest: "sha256:bb".to_string(),
        record_id: None,
        supersedes: None,
        relation_claim: Some(RelationClaim {
            relation: RelationType::Produced,
            from: build(),
            to: artifact(),
            from_kind: NodeKind::Build,
            to_kind: NodeKind::Artifact,
        }),
    };
    let event = EventEnvelope::builder(
        EventId::new("evt-4"),
        account(),
        EventType::EvidenceSuperseded,
    )
    .typed_payload(no_supersedes)
    .expect("the payload serializes")
    .build();
    let changes = projector.project(&event).expect("the event projects");
    assert!(
        changes.is_empty(),
        "without a superseded evidence there is no withdrawal: {changes:?}"
    );
}

/// P7 (HSP-475) The two-step withdrawal of a deployment claim: an
/// accepted `withdrawn` observation revises the previous observation
/// and temporarily supports the same relation; a superseded event
/// then withdraws the withdrawal's own support. Applied in order,
/// the net is a relation with no support — and both steps are in
/// the history that produced them.
#[test]
fn p7_the_two_step_withdrawal_leaves_the_relation_without_support() {
    let projector = EvidenceGraphProjector::new();
    let deployment =
        Hrn::from_string("hrn:hodei:artifacts:eu-west-1:acme:deployment/lab/apps/Deployment/web")
            .expect("an HRN");
    let claim = RelationClaim {
        relation: RelationType::DeployedAs,
        from: artifact(),
        to: deployment.clone(),
        from_kind: NodeKind::Artifact,
        to_kind: NodeKind::Deployment,
    };
    // The identities the acceptance derives: the support is named by
    // the content digest, the record by its derived identity, whose
    // last segment is that digest.
    let observed_digest = format!("sha256:{}", "a".repeat(64));
    let withdrawn_digest = format!("sha256:{}", "b".repeat(64));
    let observed_record = EvidenceId::new(format!(
        "evd-deployment_observation-k8s-deployment-collector-k8s:lab/apps/Deployment/web#web@{short}-{observed_digest}",
        short = "a".repeat(12)
    ));
    let withdrawn_record = EvidenceId::new(format!(
        "evd-deployment_observation-k8s-deployment-collector-k8s:lab/apps/Deployment/web#web@{short}-{withdrawn_digest}",
        short = "a".repeat(12)
    ));
    let accepted = |event_id: &str,
                    support: &str,
                    supersedes: Option<EvidenceId>|
     -> EventEnvelope {
        let payload = EvidencePayload {
            evidence_id: EvidenceId::new(support),
            tenant_hrn: account(),
            content_digest: support.to_string(),
            record_id: None,
            supersedes,
            relation_claim: Some(claim.clone()),
        };
        EventEnvelope::builder(
            EventId::new(event_id),
            account(),
            EventType::EvidenceAccepted,
        )
        .stream("tenant-acme", 0)
        .occurred_at(moment())
        .recorded_at(moment())
        .typed_payload(payload)
        .expect("the payload serializes")
        .build()
    };

    // Step 0: the observation supports DeployedAs.
    let first = projector
        .project(&accepted("evt-obs", &observed_digest, None))
        .expect("the observation projects");
    assert_eq!(first.relations.len(), 1);
    assert!(first.withdrawals.is_empty());

    // Step 1: the withdrawn observation revises it — the changeset
    // supports the same relation with the withdrawal and withdraws
    // the previous support in the same step.
    let second = projector
        .project(&accepted(
            "evt-wd",
            &withdrawn_digest,
            Some(observed_record.clone()),
        ))
        .expect("the withdrawal projects");
    assert_eq!(second.relations.len(), 1, "the withdrawal carries the old claim");
    // Both names of the replaced support are withdrawn: the derived
    // record identity and the digest it ends with, under which the
    // historical acceptance recorded it.
    assert_eq!(second.withdrawals.len(), 2);
    assert!(
        second
            .withdrawals
            .iter()
            .any(|w| w.evidence_id == EvidenceId::new(&observed_digest)),
        "the revision withdraws the observed support: {:?}",
        second.withdrawals
    );
    assert!(
        second
            .withdrawals
            .iter()
            .any(|w| w.evidence_id == observed_record)
    );

    // Step 2: the superseded event withdraws the withdrawal's support.
    let superseded_payload = EvidencePayload {
        evidence_id: EvidenceId::new(&withdrawn_digest),
        tenant_hrn: account(),
        content_digest: withdrawn_digest.clone(),
        record_id: None,
        supersedes: Some(withdrawn_record.clone()),
        relation_claim: Some(claim.clone()),
    };
    let third_event = EventEnvelope::builder(
        EventId::new("evt-wd-superseded"),
        account(),
        EventType::EvidenceSuperseded,
    )
    .stream("tenant-acme", 2)
    .occurred_at(moment())
    .recorded_at(moment())
    .typed_payload(superseded_payload)
    .expect("the payload serializes")
    .build();
    let third = projector.project(&third_event).expect("the superseded projects");
    assert_eq!(third.relations.len(), 0, "nothing is re-asserted");
    assert_eq!(third.withdrawals.len(), 2);
    assert!(
        third
            .withdrawals
            .iter()
            .any(|w| w.evidence_id == EvidenceId::new(&withdrawn_digest)),
        "the withdrawn support is the withdrawal's own: {:?}",
        third.withdrawals
    );
    assert!(
        third
            .withdrawals
            .iter()
            .any(|w| w.evidence_id == withdrawn_record),
        "the withdrawn record is named too: {:?}",
        third.withdrawals
    );

    // Applied in order, no support of the relation remains.
    let mut supports: std::collections::BTreeSet<(String, String)> =
        std::collections::BTreeSet::new();
    for changes in [&first, &second, &third] {
        for relation in &changes.relations {
            supports.insert((
                relation.identity(),
                relation.evidence_id.to_string(),
            ));
        }
        for withdrawal in &changes.withdrawals {
            supports.remove(&(
                withdrawal.identity(),
                withdrawal.evidence_id.to_string(),
            ));
        }
    }
    assert!(
        supports.is_empty(),
        "the net of the two steps is a relation without support: {supports:?}"
    );
}

/// The payload shape the acceptance writes for a REVISION: the support is
/// named with the content digest of the new statement, and the evidence the
/// revision replaces is named with the derived identity of the previous
/// record, whose last segment is that statement's digest.
fn revision_event() -> EventEnvelope {
    let claim = RelationClaim {
        relation: RelationType::Produced,
        from: build(),
        to: artifact(),
        from_kind: NodeKind::Build,
        to_kind: NodeKind::Artifact,
    };
    let payload = EvidencePayload {
        evidence_id: EvidenceId::new(
            "sha256:beeaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ),
        tenant_hrn: account(),
        content_digest: "sha256:beeaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            .to_string(),
        record_id: None,
        supersedes: Some(EvidenceId::new(
            "evd-provenance-pipelinek-acme/run-01/sha256:old-sha256:aa99999999999999999999999999999999999999999999999999999999999999",
        )),
        relation_claim: Some(claim),
    };

    EventEnvelope::builder(
        EventId::new("evt-5"),
        account(),
        EventType::EvidenceAccepted,
    )
    .stream("tenant-acme", 2)
    .occurred_at(moment())
    .recorded_at(moment())
    .typed_payload(payload)
    .expect("the payload serializes")
    .build()
}

/// P7 An accepted revision withdraws the support the previous evidence had
/// on the relation it claims, named the way the acceptance named it: the
/// digest the derived identity of the superseded record ends with.
#[test]
fn p7_an_accepted_revision_withdraws_the_support_it_replaces() {
    let projector = EvidenceGraphProjector::new();
    let changes = projector
        .project(&revision_event())
        .expect("the event projects");

    assert_eq!(
        changes.relations.len(),
        1,
        "the revision asserts its own support: {:?}",
        changes.relations
    );
    // The withdrawal names the replaced support under both names the
    // acceptance may have recorded it by: the derived record identity
    // and the digest that identity ends with.
    assert_eq!(
        changes.withdrawals.len(),
        2,
        "the revision withdraws the replaced support: {:?}",
        changes.withdrawals
    );
    let withdrawal = changes
        .withdrawals
        .iter()
        .find(|w| {
            w.evidence_id
                == EvidenceId::new(
                    "sha256:aa99999999999999999999999999999999999999999999999999999999999999",
                )
        })
        .expect("the withdrawn support is the digest the superseded identity ends with");
    assert!(changes.withdrawals.iter().any(|w| {
        w.evidence_id
            == EvidenceId::new(
                "evd-provenance-pipelinek-acme/run-01/sha256:old-sha256:aa99999999999999999999999999999999999999999999999999999999999999",
            )
    }));
    assert_eq!(withdrawal.relation, RelationType::Produced);
    assert_eq!(withdrawal.from, build());
    assert_eq!(withdrawal.to, artifact());
    assert_eq!(withdrawal.tenant_hrn, account());
}

/// P7 A revision withdraws ONLY the support of the relation it claims: the
/// relation another claim of the same evidence holds up keeps its support.
#[test]
fn p7_a_revision_leaves_every_other_support_where_it_was() {
    let projector = EvidenceGraphProjector::new();

    // The produced claim of the statement, already projected.
    let produced = accepted_event();
    let produced_changes = projector.project(&produced).expect("the event projects");
    assert_eq!(produced_changes.withdrawals.len(), 0);

    // The used-source claim of the SAME statement: another relation, the
    // same support, and no withdrawal of its own.
    let used_source_claim = RelationClaim {
        relation: RelationType::UsedSource,
        from: build(),
        to: Hrn::from_string(
            "hrn:hodei:artifacts:eu-west-1:acme:SourceRevision/0123456789abcdef0123456789abcdef01234567",
        )
        .expect("an HRN"),
        from_kind: NodeKind::Build,
        to_kind: NodeKind::SourceRevision,
    };
    let used_source = EventEnvelope::builder(
        EventId::new("evt-6"),
        account(),
        EventType::EvidenceAccepted,
    )
    .stream("tenant-acme", 3)
    .occurred_at(moment())
    .recorded_at(moment())
    .typed_payload(EvidencePayload {
        evidence_id: EvidenceId::new("sha256:aa"),
        tenant_hrn: account(),
        content_digest: "sha256:aa".to_string(),
        record_id: None,
        supersedes: None,
        relation_claim: Some(used_source_claim),
    })
    .expect("the payload serializes")
    .build();
    let used_changes = projector.project(&used_source).expect("the event projects");
    assert_eq!(
        used_changes.relations.len(),
        1,
        "the second claim is its own relation"
    );
    assert_eq!(
        used_changes.relations[0].evidence_id,
        EvidenceId::new("sha256:aa"),
        "both claims carry the same statement as their support"
    );

    // The revision of the produced claim withdraws the produced support and
    // nothing else: the used-source relation is not named by it.
    let revision = projector
        .project(&revision_event())
        .expect("the event projects");
    assert_eq!(revision.withdrawals.len(), 2);
    let withdrawal = &revision.withdrawals[0];
    assert_eq!(withdrawal.relation, RelationType::Produced);
    assert_eq!(withdrawal.from, build());
    assert_eq!(withdrawal.to, artifact());
}

/// P7 A revision whose superseded identity carries no digest is withdrawn
/// under its own name: nothing is invented when the name does not parse.
#[test]
fn p7_a_superseded_identity_without_a_digest_is_withdrawn_verbatim() {
    let projector = EvidenceGraphProjector::new();
    let claim = RelationClaim {
        relation: RelationType::Produced,
        from: build(),
        to: artifact(),
        from_kind: NodeKind::Build,
        to_kind: NodeKind::Artifact,
    };
    let event = EventEnvelope::builder(
        EventId::new("evt-7"),
        account(),
        EventType::EvidenceAccepted,
    )
    .stream("tenant-acme", 4)
    .occurred_at(moment())
    .recorded_at(moment())
    .typed_payload(EvidencePayload {
        evidence_id: EvidenceId::new("sha256:cc"),
        tenant_hrn: account(),
        content_digest: "sha256:cc".to_string(),
        record_id: None,
        supersedes: Some(EvidenceId::new("evd-1")),
        relation_claim: Some(claim),
    })
    .expect("the payload serializes")
    .build();

    let changes = projector.project(&event).expect("the event projects");
    assert_eq!(changes.withdrawals.len(), 1);
    assert_eq!(
        changes.withdrawals[0].evidence_id,
        EvidenceId::new("evd-1"),
        "a name that carries no digest is withdrawn as it is"
    );
}
