//! The selective reevaluation of trust changes, over the REAL graph
//! lane.
//!
//! Gated on HODEI_GRAPH_IT_ENDPOINT like every IT of the stack, and run
//! serially. What it proves, against the real engine:
//!
//! - THE VERSIONED EVALUATION IS A DEPENDENCY: the specification, the
//!   evaluator and the signing roots the evaluator publishes enter the
//!   SAME read-set the graph already uses (policy stamps inside the
//!   manifest, the evaluation source in the same generations vector),
//!   and their change expires ONLY the conclusions that declared it.
//! - SELECTIVITY (the table): an evaluator change, a foreign relation
//!   and another subject's evidence each touch only what declared them;
//!   nothing is invalidated wholesale.
//! - REAL RECOVERY: the deltas are read back from the ledger from where
//!   the reader stopped -- a crash in the middle of a page loses
//!   nothing and counts nothing twice, and the changes converge to the
//!   same set whatever the quota was.
//! - UNCERTAINTY IS NOT CURRENCY: a conclusion whose evaluation cannot
//!   be consulted, or whose content could not be established, is NEVER
//!   kept as current.
//! - THE REUSE IS MEASURED: the plan counts reused, reevaluated (with
//!   the reason and what it said before) and queued, states the
//!   ESTIMATED avoided time as an estimate, and leaves the measured
//!   time to whoever executes.
//!
//! Every assertion is by MEMBERSHIP: the tenant, its relations and its
//! evidence are the ones this IT seeded, with a fresh account per run,
//! and no global census is read.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hodei_evidence::application::projection::{ProjectionDelivery, ProjectionFrontier};
use hodei_evidence::domain::delta::{
    RelationDeltaKind, RelationDeltaLedger, RelationDeltaSubscription,
};
use hodei_evidence::domain::graph::{GraphChangeSet, GraphNode, GraphRelation, GraphRelationWithdrawal, NodeKind, RelationType};
use hodei_evidence_storage::{DgraphDeltaLedger, DgraphProjectionFrontier};
use hodei_graph_client::{GraphClient, GraphClientConfig, schema::ensure_ready};
use hodei_investigator::freshness::{
    ChangeKind, ChangedReference, CurrentWorld, EVALUATION_EVALUATOR_RESOURCE, EVALUATION_SOURCE,
    EvaluationStamp, EvaluationWorld, Freshness, GRAPH_SOURCE, ReevalDecision, ReevalReason,
    judge_with_evaluation, plan_reeval,
};
use hodei_investigator::read_set::{ReadKind, ReadSet, ReadStamp, TrustEvaluationDeclaration};
use kernel::Hrn;

/// The evaluation the deployment runs at the start of the sequence.
fn the_first_evaluation() -> EvaluationStamp {
    EvaluationStamp::new("v1.2", "assessor/2")
        .with_root("hodei-signing-root", "sha256:root-key-a")
}

/// The evaluation after the deterministic upgrade: the same spec, the
/// same root, a NEW evaluator version.
fn the_next_evaluation() -> EvaluationStamp {
    EvaluationStamp::new("v1.2", "assessor/3")
        .with_root("hodei-signing-root", "sha256:root-key-a")
}

fn config_from_env() -> Option<GraphClientConfig> {
    let endpoint = std::env::var("HODEI_GRAPH_IT_ENDPOINT").ok()?;
    let ca = std::env::var("HODEI_GRAPH_IT_CA").unwrap_or_default();
    let server_name = std::env::var("HODEI_GRAPH_IT_SERVER_NAME").unwrap_or_default();
    let user = std::env::var("HODEI_GRAPH_IT_USER").unwrap_or_default();
    let password = std::env::var("HODEI_GRAPH_IT_PASSWORD").unwrap_or_default();
    let mut text = format!(
        "endpoint = \"{endpoint}\"\n\n[tls]\nenabled = {enabled}\nca_cert_path = \"{ca}\"\n",
        enabled = !ca.is_empty()
    );
    if !server_name.is_empty() {
        text.push_str(&format!("server_name = \"{server_name}\"\n"));
    }
    if !user.is_empty() {
        text.push_str(&format!(
            "\n[credentials]\nuserid = \"{user}\"\npassword = \"{password}\"\n"
        ));
    }
    Some(GraphClientConfig::from_toml_str(&text).expect("the IT configuration validates"))
}

/// Connects and logs in, or skips the calling test when no server is
/// configured, like every IT of the stack does.
async fn connect_or_skip() -> Option<Arc<GraphClient>> {
    let Some(config) = config_from_env() else {
        if std::env::var("HODEI_REQUIRE_IT").ok().as_deref() == Some("1") {
            panic!("HODEI_REQUIRE_IT=1 is set but HODEI_GRAPH_IT_ENDPOINT is missing");
        }
        eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set; the real-ledger run is gated");
        return None;
    };
    let mut client = GraphClient::connect(config).await.expect("Dgraph connects");
    for attempt in 1..=5 {
        match client.login().await {
            Ok(()) => break,
            Err(error) if attempt < 5 => {
                eprintln!("login not ready (attempt {attempt}): {error}; retrying");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(error) => panic!("Dgraph ACL login never became ready: {error}"),
        }
    }
    ensure_ready(&client)
        .await
        .expect("the versioned schema boots");
    Some(Arc::new(client))
}

fn nonce() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos()
        .to_string()
}

/// The tenant of this run: a FRESH account per run, so the assertions
/// are the baseline of what this IT seeded and of nothing else.
fn tenant() -> Hrn {
    let account = format!("it478{}", &nonce()[8..]);
    Hrn::from_string(&format!(
        "hrn:hodei:artifacts:eu-west-1:{account}:Artifact/hsp478"
    ))
    .expect("a valid tenant HRN")
}

fn hrn_of(tenant: &Hrn, kind: &str, name: &str) -> Hrn {
    Hrn::from_string(&format!(
        "hrn:hodei:artifacts:eu-west-1:{}:{kind}/{name}",
        tenant.account_id()
    ))
    .expect("a valid HRN")
}

/// The relation this IT seeds, said the way the deltas name it.
fn the_relation_identity(tenant: &Hrn) -> String {
    format!(
        "contains|{}|{}",
        hrn_of(tenant, "Artifact", "app-under-analysis"),
        hrn_of(tenant, "Component", "lib-vulnerable")
    )
}

#[tokio::test]
async fn the_versioned_evaluation_selects_what_is_reevaluated_over_the_real_ledger() {
    let Some(client) = connect_or_skip().await else {
        return;
    };
    let tenant = tenant();
    let namespace = format!("ns-{}", tenant.account_id());
    let frontier = Arc::new(
        DgraphProjectionFrontier::open(client.clone(), &namespace)
            .await
            .expect("the frontier opens"),
    );
    let ledger = Arc::new(DgraphDeltaLedger::new(frontier.clone()));
    let delivery = Arc::new(AtomicU64::new(0));
    let consumer_tag = format!("it478-{}", tenant.account_id());

    // -- The baseline: the analysis world of THIS tenant, seeded --
    let artifact = hrn_of(&tenant, "Artifact", "app-under-analysis");
    let component = hrn_of(&tenant, "Component", "lib-vulnerable");
    let seed = GraphChangeSet::empty()
        .with_node(GraphNode::new(artifact.clone(), tenant.clone(), NodeKind::Artifact, chrono::Utc::now()))
        .with_node(GraphNode::new(component.clone(), tenant.clone(), NodeKind::Component, chrono::Utc::now()))
        .with_node(GraphNode::new(
            hrn_of(&tenant, "Evidence", "ev-478-1"),
            tenant.clone(),
            NodeKind::Evidence,
            chrono::Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::Contains,
            artifact.clone(),
            component.clone(),
            tenant.clone(),
            hodei_evidence::EvidenceId::new("ev-478-1"),
            chrono::Utc::now(),
        ))
        .with_cause("evt-478-seed");
    say(&frontier, &delivery, &consumer_tag, seed).await;

    let version_at_read = ledger
        .version_of(&tenant)
        .await
        .expect("the version of the tenant's story");
    assert!(
        version_at_read >= 1,
        "the seeded relation said one delta for THIS tenant"
    );

    // The two conclusions the sequence follows: one DECLARES the trust
    // evaluation it was made under, the other reads the same content
    // and declares no evaluation. The manifests are the same manifest
    // the graph's conclusions already write, plus the evaluation
    // dependency INSIDE it.
    let evaluation = the_first_evaluation();
    let mut declaring = ReadSet::empty();
    declaring.generation(GRAPH_SOURCE, version_at_read);
    declaring.read(ReadStamp::relation(the_relation_identity(&tenant), "ev-478-1"));
    declaring.read(ReadStamp::evidence("ev-478-1", "sha256:ev-478-1-digest"));
    declaring.declare_trust_evaluation(&evaluation);
    assert!(
        declaring.declares_trust_evaluation(),
        "the declaration is in the manifest, not on a parallel side"
    );

    let mut content_only = ReadSet::empty();
    content_only.generation(GRAPH_SOURCE, version_at_read);
    content_only.read(ReadStamp::relation(the_relation_identity(&tenant), "ev-478-1"));
    content_only.read(ReadStamp::evidence("ev-478-1", "sha256:ev-478-1-digest"));

    // The world at the read: the graph at the version read, the
    // evidence as read, the evaluation as run.
    let world_at_read = |evaluation: Option<EvaluationStamp>| EvaluationWorld {
        world: CurrentWorld {
            generations: vec![(GRAPH_SOURCE.to_string(), version_at_read)],
            digests: vec![("ev-478-1".to_string(), "sha256:ev-478-1-digest".to_string())],
            changes: Vec::new(),
            unreachable: Vec::new(),
        },
        evaluation,
    };

    // -- Baseline: both conclusions are CURRENT over their world --
    assert_eq!(
        judge_with_evaluation(&declaring, &world_at_read(Some(evaluation.clone()))),
        Freshness::Current,
        "the baseline of this tenant holds for the declaring conclusion"
    );
    assert_eq!(
        judge_with_evaluation(&content_only, &world_at_read(Some(evaluation.clone()))),
        Freshness::Current,
        "the baseline holds for the content-only conclusion too"
    );

    // -- The deterministic sequence, part one: a FOREIGN relation of
    // this tenant's story is withdrawn. Nothing the conclusions read
    // moved, and the version moves. --
    let other_component = hrn_of(&tenant, "Component", "lib-foreign");
    let foreign = GraphChangeSet::empty()
        .with_node(GraphNode::new(other_component.clone(), tenant.clone(), NodeKind::Component, chrono::Utc::now()))
        .with_node(GraphNode::new(
            hrn_of(&tenant, "Evidence", "ev-478-2"),
            tenant.clone(),
            NodeKind::Evidence,
            chrono::Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::Contains,
            artifact.clone(),
            other_component.clone(),
            tenant.clone(),
            hodei_evidence::EvidenceId::new("ev-478-2"),
            chrono::Utc::now(),
        ))
        .with_cause("evt-478-foreign");
    say(&frontier, &delivery, &consumer_tag, foreign).await;

    let current_version = ledger.version_of(&tenant).await.expect("the version moved");
    assert!(
        current_version > version_at_read,
        "the tenant's story moved: {version_at_read} -> {current_version}"
    );
    let foreign_changes = the_changes_since(&ledger, &tenant, version_at_read).await;
    assert!(
        foreign_changes
            .iter()
            .all(|change| change.resource.ends_with(&other_component.to_string())
                && change.what == ChangeKind::Added),
        "membership: every change names THIS tenant's foreign relation: {foreign_changes:?}"
    );

    let world_after_foreign = EvaluationWorld {
        world: CurrentWorld {
            generations: vec![(GRAPH_SOURCE.to_string(), current_version)],
            digests: vec![("ev-478-1".to_string(), "sha256:ev-478-1-digest".to_string())],
            changes: foreign_changes,
            unreachable: Vec::new(),
        },
        evaluation: Some(evaluation.clone()),
    };
    // THE TABLE: the foreign addition invalidates NOTHING -- not the
    // declaring conclusion, not the content-only one.
    assert_eq!(
        judge_with_evaluation(&declaring, &world_after_foreign),
        Freshness::Current,
        "a source foreign to the conclusion does not invalidate it"
    );
    assert_eq!(
        judge_with_evaluation(&content_only, &world_after_foreign),
        Freshness::Current
    );

    // -- The deterministic sequence, part two: the relation the
    // conclusions REST ON is withdrawn. Both expire, and say WHICH
    // relation, by membership of this tenant. --
    let own_withdrawal = GraphChangeSet::empty().with_withdrawal(GraphRelationWithdrawal::new(
        RelationType::Contains,
        artifact.clone(),
        component.clone(),
        tenant.clone(),
        hodei_evidence::EvidenceId::new("ev-478-1"),
        chrono::Utc::now(),
    ))
    .with_cause("evt-478-own");
    say(&frontier, &delivery, &consumer_tag, own_withdrawal).await;

    let version_after_own = ledger.version_of(&tenant).await.expect("the version moved again");
    let own_changes = the_changes_since(&ledger, &tenant, version_at_read).await;
    let own_identity = the_relation_identity(&tenant);
    assert!(
        own_changes
            .iter()
            .any(|change| change.resource == own_identity && change.what == ChangeKind::Removed),
        "membership: the own withdrawal is among the changes: {own_changes:?}"
    );
    let world_after_own = EvaluationWorld {
        world: CurrentWorld {
            generations: vec![(GRAPH_SOURCE.to_string(), version_after_own)],
            digests: vec![("ev-478-1".to_string(), "sha256:ev-478-1-digest".to_string())],
            changes: own_changes,
            unreachable: Vec::new(),
        },
        evaluation: Some(evaluation.clone()),
    };
    match judge_with_evaluation(&declaring, &world_after_own) {
        Freshness::Stale { changed } => {
            assert!(
                changed
                    .iter()
                    .any(|change| change.resource == own_identity),
                "the staleness names THIS tenant's relation: {changed:?}"
            );
        }
        other => panic!("a withdrawn support expires what rested on it: {other:?}"),
    }
    assert!(
        judge_with_evaluation(&content_only, &world_after_own).is_stale(),
        "the content-only conclusion rests on the same relation: it expires too"
    );

    // -- The recovery, for real: from the version at the read, a reader
    // that takes ONE delta per page, crashes, and comes back, converges
    // to the same set a single big page gets. What was counted once is
    // never counted twice. --
    let subscription = RelationDeltaSubscription::new(tenant.clone(), [RelationType::Contains]);
    let mut crashed_reader: Vec<ChangedReference> = Vec::new();
    let mut cursor = version_at_read;
    loop {
        let (page, stopped) = ledger
            .pending(&subscription, cursor, 1)
            .await
            .expect("a page of one");
        for (_, delta) in &page {
            crashed_reader.extend(changes_of(delta));
        }
        if page.len() < 1 || stopped <= cursor {
            break;
        }
        cursor = stopped;
    }
    let (whole_page, _) = ledger
        .pending(&subscription, version_at_read, 512)
        .await
        .expect("the whole page");
    let mut one_shot: Vec<ChangedReference> = Vec::new();
    for (_, delta) in &whole_page {
        one_shot.extend(changes_of(delta));
    }
    assert!(
        !crashed_reader.is_empty(),
        "the crashed reader recovered the deltas from its cursor"
    );
    assert_eq!(
        crashed_reader, one_shot,
        "recovery converges: the same changes whatever the quota was"
    );
    // Membership and no double count: the own relation was withdrawn
    // ONCE, and every change names THIS tenant's relation set.
    let own_identity = the_relation_identity(&tenant);
    assert_eq!(
        crashed_reader
            .iter()
            .filter(|change| change.resource == own_identity && change.what == ChangeKind::Removed)
            .count(),
        1,
        "the own withdrawal was recovered exactly once"
    );

    // -- The deterministic sequence, part three: the EVALUATION moves
    // (the evaluator version is upgraded). Over a STILL world, only the
    // conclusion that declared the evaluation expires, saying which
    // dependency and what it said before; the content-only one is
    // REUSED. --
    let next = the_next_evaluation();
    let world_after_upgrade = EvaluationWorld {
        world: CurrentWorld {
            generations: vec![(GRAPH_SOURCE.to_string(), version_at_read)],
            digests: vec![("ev-478-1".to_string(), "sha256:ev-478-1-digest".to_string())],
            changes: Vec::new(),
            unreachable: Vec::new(),
        },
        evaluation: Some(next.clone()),
    };
    match judge_with_evaluation(&declaring, &world_after_upgrade) {
        Freshness::Stale { changed } => {
            assert_eq!(changed.len(), 1, "one dependency moved: {changed:?}");
            assert_eq!(changed[0].source, EVALUATION_SOURCE);
            assert_eq!(changed[0].resource, EVALUATION_EVALUATOR_RESOURCE);
            assert_eq!(changed[0].what, ChangeKind::Changed);
        }
        other => panic!("the evaluator upgrade expires what declared it: {other:?}"),
    }
    assert_eq!(
        judge_with_evaluation(&content_only, &world_after_upgrade),
        Freshness::Current,
        "the evaluation is foreign to the conclusion that never declared it"
    );
    // A root the conclusion pinned, gone from the deployment: GONE.
    let without_root = EvaluationStamp::new("v1.2", "assessor/2");
    let world_without_root = EvaluationWorld {
        world: CurrentWorld {
            generations: vec![(GRAPH_SOURCE.to_string(), version_at_read)],
            digests: vec![("ev-478-1".to_string(), "sha256:ev-478-1-digest".to_string())],
            changes: Vec::new(),
            unreachable: Vec::new(),
        },
        evaluation: Some(without_root),
    };
    match judge_with_evaluation(&declaring, &world_without_root) {
        Freshness::Stale { changed } => {
            assert_eq!(changed[0].what, ChangeKind::Gone, "{changed:?}");
        }
        other => panic!("a root the deployment no longer has expires: {other:?}"),
    }

    // -- Uncertainty is not currency: a deployment that cannot say
    // which evaluation it runs does NOT keep a declaring conclusion as
    // current. --
    let uncertain_world = EvaluationWorld::evaluation_unreachable(CurrentWorld {
        generations: vec![(GRAPH_SOURCE.to_string(), version_at_read)],
        digests: vec![("ev-478-1".to_string(), "sha256:ev-478-1-digest".to_string())],
        changes: Vec::new(),
        unreachable: Vec::new(),
    });
    assert!(
        judge_with_evaluation(&declaring, &uncertain_world).is_unknown(),
        "what cannot be checked never says it is current"
    );

    // -- The plan: the reuse is counted, with the reason and the queue,
    // and the ESTIMATE is distinct from the MEASURED. --
    let conclusions = [
        ("declaring", &declaring),
        ("content-only", &content_only),
    ];
    let mut plan = plan_reeval(conclusions, &world_after_upgrade, 400);
    assert_eq!(plan.reused, 1, "only the content-only analysis is reused");
    assert_eq!(plan.reevaluated, 1, "the declaring conclusion is reevaluated");
    assert_eq!(plan.queued, 0, "nothing here is uncertain");
    assert_eq!(
        plan.estimated_avoided_ms, 400,
        "the ESTIMATE of one avoided analysis, said as an estimate"
    );
    assert_eq!(plan.measured_ms, None, "nobody has measured anything yet");
    let entry = plan
        .entries
        .iter()
        .find(|entry| entry.conclusion == "declaring")
        .expect("the declaring entry");
    match &entry.decision {
        ReevalDecision::Reevaluate {
            reason: ReevalReason::EvaluationChanged { what, previous },
        } => {
            assert_eq!(what, EVALUATION_EVALUATOR_RESOURCE);
            assert_eq!(previous, "assessor/2", "the reason says what it said before");
        }
        other => panic!("the reason is the evaluation change: {other:?}"),
    }
    let started = Instant::now();
    // The execution the caller measures: the reevaluation of the one
    // conclusion (here, a deterministic stand-in for the work).
    std::thread::sleep(std::time::Duration::from_millis(5));
    plan.measured(started.elapsed().as_millis() as u64);
    assert_ne!(
        plan.measured_ms, Some(plan.estimated_avoided_ms),
        "the measured time is its own number, never the estimate"
    );
}

/// The changes of THIS tenant since a version, read back from the real
/// ledger through the same subscription the freshness check uses.
async fn the_changes_since(
    ledger: &DgraphDeltaLedger,
    tenant: &Hrn,
    after: u64,
) -> Vec<ChangedReference> {
    let subscription = RelationDeltaSubscription::new(tenant.clone(), [RelationType::Contains]);
    let mut changes: Vec<ChangedReference> = Vec::new();
    let mut cursor = after;
    for _ in 0..16 {
        let (page, stopped) = ledger
            .pending(&subscription, cursor, 512)
            .await
            .expect("the deltas of the tenant");
        for (_, delta) in &page {
            assert!(
                delta.tenant == *tenant,
                "membership: the ledger answered a delta of another tenant"
            );
            changes.extend(changes_of(delta));
        }
        if page.len() < 512 || stopped <= cursor {
            return changes;
        }
        cursor = stopped;
    }
    panic!("the changes did not fit in the work of the IT");
}

/// A delta of the ledger, said the way the freshness check says it.
fn changes_of(
    delta: &hodei_evidence::domain::delta::RelationDelta,
) -> Vec<ChangedReference> {
    vec![ChangedReference {
        source: GRAPH_SOURCE.to_string(),
        kind: ReadKind::Relation,
        resource: delta.identity(),
        evidence: delta.evidence.to_string(),
        what: match delta.kind {
            RelationDeltaKind::Added => ChangeKind::Added,
            RelationDeltaKind::Removed => ChangeKind::Removed,
            RelationDeltaKind::SupportChanged => ChangeKind::Changed,
        },
    }]
}

/// Says one change through the frontier, the way the projection does:
/// the delta is said once, with its version and its cause.
async fn say(
    frontier: &DgraphProjectionFrontier,
    delivery: &AtomicU64,
    consumer: &str,
    changes: GraphChangeSet,
) {
    let position = delivery.fetch_add(1, Ordering::SeqCst);
    frontier
        .apply_and_checkpoint(
            changes,
            &ProjectionDelivery {
                consumer: consumer.to_string(),
                stream_id: "selective-reeval".to_string(),
                position,
                event_id: format!("evt-{position}"),
            },
        )
        .await
        .expect("the change goes through the frontier");
}
