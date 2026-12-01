//! HSP-202: the impact view of the risk on the NATIVE Dgraph engine —
//! the same graph the walk reads, no second database.
//!
//! Gated on HODEI_GRAPH_IT_ENDPOINT like every IT of the stack. What it
//! proves, against the real engine:
//!
//! - PARITY (AC1): the materialized view says what the authoritative
//!   walk says — the same subjects, the same depths — including the
//!   522-subject benchmark fixture.
//! - SELECTIVE INVALIDATION (AC1): a relation delta, a VEX statement
//!   and a withdrawn support invalidate ONLY the advisories whose route
//!   they touch — the write is per delta, through the frontier of
//!   HSP-199, never a global recompute. A re-delivery repeats nothing.
//! - THE LAG IS SAID (AC2): the watermark of each route is the delta
//!   version it is complete up to; a view left behind answers from the
//!   bounded walk of NOW and says which watermark it substituted, and
//!   `is_current` is false while there is lag. The consumer's own
//!   watermark is explicit state in the engine — a restart resumes
//!   where it said it was.
//! - THE BUDGET IS SAID (AC2): every walk runs under limits and
//!   carries its TraversalTrace; the cost of maintaining the view per
//!   delta is measured and printed for the evidence; a walk that hits
//!   a bound REFUSES to materialize a partial answer.
//!
//! The fixture is the oracle's: a vulnerable component held by N
//! artifacts, so the benchmark case (N=521, 522 subjects with the
//! component) runs against the real engine.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use hodei_evidence::application::projection::ProjectionDelivery;
use hodei_evidence::application::projection::ProjectionFrontier;
use hodei_evidence::domain::delta::{RelationDelta, RelationDeltaKind, RelationDeltaSubscription};
use hodei_evidence::domain::graph::{NodeKind, RelationType};
use hodei_evidence::ports::graph::{GraphReadLimits, GraphWriter, WalkBudget};
use hodei_evidence::{
    EvidenceId, GraphChangeSet, GraphNode, GraphRelation, GraphRelationWithdrawal,
};
use hodei_evidence_storage::{DgraphGraphStore, DgraphProjectionFrontier};
use hodei_graph_client::{GraphClient, GraphClientConfig, schema::ensure_ready};
use hodei_risk::case::{BlastRadius, SubjectDepth};
use hodei_risk_storage::dgraph_view::{DgraphImpactView, blast_radius_dgraph, walk_impact_dgraph};
use hodei_risk_storage::impact_view::Freshness;
use kernel::Hrn;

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

async fn connect() -> Option<Arc<GraphClient>> {
    let Some(config) = config_from_env() else {
        if std::env::var("HODEI_REQUIRE_IT").ok().as_deref() == Some("1") {
            panic!("HODEI_REQUIRE_IT=1 is set but HODEI_GRAPH_IT_ENDPOINT is missing");
        }
        eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set");
        return None;
    };
    let started = Instant::now();
    let mut client = GraphClient::connect(config).await.expect("Dgraph connects");
    client.login().await.expect("Dgraph ACL login succeeds");
    let report = ensure_ready(&client)
        .await
        .expect("the versioned schema boots");
    eprintln!(
        "schema boot: decision={:?} binary_version={} stored_version={:?} applied={} elapsed_ms={}",
        report.decision,
        report.binary_version,
        report.stored_version,
        report.applied,
        started.elapsed().as_millis(),
    );
    Some(Arc::new(client))
}

fn nonce() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos()
        .to_string()
}

fn tenant(tag: &str) -> Hrn {
    let account = format!("it{tag}{}", &nonce()[8..]);
    Hrn::from_string(&format!(
        "hrn:hodei:artifacts:eu-west-1:{account}:Artifact/hsp202"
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

fn node(tenant: &Hrn, kind: NodeKind, name: &str) -> GraphNode {
    GraphNode::new(
        hrn_of(tenant, kind_name(&kind), name),
        tenant.clone(),
        kind,
        Utc::now(),
    )
}

fn kind_name(kind: &NodeKind) -> &str {
    match kind {
        NodeKind::Repository => "Repository",
        NodeKind::SourceRevision => "SourceRevision",
        NodeKind::Build => "Build",
        NodeKind::Artifact => "Artifact",
        NodeKind::Deployment => "Deployment",
        NodeKind::Evidence => "Evidence",
        NodeKind::Component => "Component",
        NodeKind::Vulnerability => "Vulnerability",
    }
}

/// The component the advisory is about.
fn the_component(tenant: &Hrn) -> Hrn {
    hrn_of(tenant, "Component", "lib-shared")
}

/// The advisory.
fn the_vulnerability(tenant: &Hrn) -> Hrn {
    hrn_of(tenant, "Vulnerability", "GHSA-view-0001")
}

/// An artifact that holds the component.
fn the_artifact(tenant: &Hrn, index: usize) -> Hrn {
    hrn_of(tenant, "Artifact", &format!("app-{index}"))
}

/// The changeset of an artifact that contains the vulnerable component,
/// with its cause — the same shape the Surreal oracle fixture uses, so
/// the same fixture is the same fixture.
fn the_contains(tenant: &Hrn, cause: &str, index: usize) -> GraphChangeSet {
    let evidence = EvidenceId::new(format!("ev-{index}"));
    let shared = EvidenceId::new("ev-shared");
    GraphChangeSet::empty()
        .with_cause(cause)
        .with_node(node(tenant, NodeKind::Component, "lib-shared"))
        .with_node(node(tenant, NodeKind::Vulnerability, "GHSA-view-0001"))
        .with_node(node(tenant, NodeKind::Artifact, &format!("app-{index}")))
        .with_node(node(tenant, NodeKind::Evidence, &format!("ev-{index}")))
        .with_node(node(tenant, NodeKind::Evidence, "ev-shared"))
        .with_relation(GraphRelation::new(
            RelationType::Contains,
            the_artifact(tenant, index),
            the_component(tenant),
            tenant.clone(),
            evidence,
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::AffectedBy,
            the_component(tenant),
            the_vulnerability(tenant),
            tenant.clone(),
            shared,
            Utc::now(),
        ))
}

/// The withdrawal of the support of ONE Contains relation, with its
/// cause — the way the evidence store retires it.
fn the_withdrawal(tenant: &Hrn, cause: &str, index: usize) -> GraphChangeSet {
    GraphChangeSet::empty()
        .with_cause(cause)
        .with_withdrawal(GraphRelationWithdrawal::new(
            RelationType::Contains,
            the_artifact(tenant, index),
            the_component(tenant),
            tenant.clone(),
            EvidenceId::new(format!("ev-{index}")),
            Utc::now(),
        ))
}

/// The changeset of a VEX statement: a NEW component the advisory is
/// about, held by a NEW artifact, asserted with its own evidence.
fn the_vex_statement(tenant: &Hrn, cause: &str, artifact_index: usize) -> GraphChangeSet {
    let component = hrn_of(tenant, "Component", &format!("lib-vex-{artifact_index}"));
    let artifact = the_artifact(tenant, artifact_index);
    GraphChangeSet::empty()
        .with_cause(cause)
        .with_node(node(
            tenant,
            NodeKind::Component,
            &format!("lib-vex-{artifact_index}"),
        ))
        .with_node(node(
            tenant,
            NodeKind::Artifact,
            &format!("app-{artifact_index}"),
        ))
        .with_node(node(
            tenant,
            NodeKind::Evidence,
            &format!("ev-vex-{artifact_index}"),
        ))
        .with_node(node(
            tenant,
            NodeKind::Evidence,
            &format!("ev-vex-b-{artifact_index}"),
        ))
        .with_relation(GraphRelation::new(
            RelationType::Contains,
            artifact,
            component.clone(),
            tenant.clone(),
            EvidenceId::new(format!("ev-vex-{artifact_index}")),
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::AffectedBy,
            component,
            the_vulnerability(tenant),
            tenant.clone(),
            EvidenceId::new(format!("ev-vex-{artifact_index}")),
            Utc::now(),
        ))
}

/// A VEX re-assertion: the SAME AffectedBy relation, a NEW evidence —
/// the support changes, the identity does not.
fn the_vex_reassert(tenant: &Hrn, cause: &str, artifact_index: usize) -> GraphChangeSet {
    let component = hrn_of(tenant, "Component", &format!("lib-vex-{artifact_index}"));
    GraphChangeSet::empty()
        .with_cause(cause)
        .with_node(node(
            tenant,
            NodeKind::Evidence,
            &format!("ev-vex-b-{artifact_index}"),
        ))
        .with_relation(GraphRelation::new(
            RelationType::AffectedBy,
            component,
            the_vulnerability(tenant),
            tenant.clone(),
            EvidenceId::new(format!("ev-vex-b-{artifact_index}")),
            Utc::now(),
        ))
}

/// One delivery through the frontier: the projector consumer of the
/// tenant stream, at the given position.
fn delivery_of(stream: &str, position: u64, event: &str) -> ProjectionDelivery {
    ProjectionDelivery {
        consumer: "graph-projector".to_owned(),
        stream_id: stream.to_owned(),
        position,
        event_id: event.to_owned(),
    }
}

/// The subscription of the risk consumer: its tenant, the closed set of
/// relation types it invalidates for.
fn the_subscription(tenant: &Hrn) -> RelationDeltaSubscription {
    RelationDeltaSubscription::new(
        tenant.clone(),
        [
            RelationType::Contains,
            RelationType::DependsOn,
            RelationType::AffectedBy,
            RelationType::DeployedAs,
        ],
    )
}

/// One serial lane per binary: the tests share the engine, and the
/// timings the evidence records are cleaner one after another.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// AC1 — the view materializes what the walk says, including the
/// 522-subject benchmark case: the Dgraph walk and the materialized
/// view agree on the SAME fixture, and the
/// read through the view carries the watermark the walk ran at.
#[tokio::test]
async fn the_view_says_what_the_walk_says_including_522_subjects() {
    let Some(client) = connect().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = tenant("522");
    let namespace = format!("ns-{}", tenant.account_id());
    let stream = format!("tenant-{}", tenant.account_id());
    let graph = Arc::new(DgraphGraphStore::new(client.clone()));
    let frontier = Arc::new(
        DgraphProjectionFrontier::open(client.clone(), &namespace)
            .await
            .expect("the frontier opens"),
    );
    let view = DgraphImpactView::new(client.clone(), graph.clone(), frontier.clone());
    let subscription = the_subscription(&tenant);

    // The benchmark load, through the frontier: every artifact that
    // holds the vulnerable component is ONE delivery, and the frontier
    // says its deltas as it goes.
    let started = Instant::now();
    for index in 0..521 {
        frontier
            .apply_and_checkpoint(
                the_contains(&tenant, "evt-load", index),
                &delivery_of(&stream, index as u64, "evt-load"),
            )
            .await
            .expect("the load goes through the frontier");
    }
    let load_ms = started.elapsed().as_millis();
    let said = view.said_version(&tenant).await.expect("the version");
    eprintln!(
        "HSP202 AC1: 521 deliveries through the frontier in {load_ms}ms, deltas said up to version {said}"
    );

    // The authoritative walk on the NATIVE engine, under limits.
    let limits = GraphReadLimits::probe();
    let started = Instant::now();
    let walk = walk_impact_dgraph(
        graph.as_ref(),
        &tenant,
        &the_vulnerability(&tenant),
        &limits,
    )
    .await
    .expect("the native walk runs");
    let walk_ms = started.elapsed().as_millis();
    eprintln!(
        "HSP202 AC1: native walk {} subjects in {walk_ms}ms -- trace: hops={} round_trips={} nodes_seen={} edges_seen={} incomplete={}",
        walk.snapshot_subjects().len(),
        walk.trace.hops_taken,
        walk.trace.round_trips,
        walk.trace.nodes_seen,
        walk.trace.edges_seen,
        walk.trace.incomplete,
    );
    assert!(
        !walk.trace.incomplete,
        "the walk answers whole: {:?}",
        walk.trace.reasons
    );
    assert_eq!(walk.snapshot_subjects().len(), 522, "the benchmark case");

    // The view, materialized from the same walk.
    let started = Instant::now();
    let snapshot = view
        .rebuild_advisory(&tenant, &the_vulnerability(&tenant))
        .await
        .expect("the view materializes");
    let rebuild_ms = started.elapsed().as_millis();
    eprintln!(
        "HSP202 AC1: the view of 522 subjects materialized in {rebuild_ms}ms at watermark {}",
        snapshot.watermark
    );
    assert_eq!(
        snapshot.subjects,
        walk.snapshot_subjects(),
        "the view says what the walk says"
    );
    assert_eq!(
        snapshot.watermark, said,
        "the watermark is the version the view is complete up to"
    );

    // The read through the view: the same, and current — nothing moved
    // since the rebuild.
    let read = view
        .read(&tenant, &the_vulnerability(&tenant))
        .await
        .expect("the read runs")
        .expect("the view is there");
    assert_eq!(read.subjects, snapshot.subjects);
    assert_eq!(read.watermark, snapshot.watermark);
    assert!(
        view.is_current(&tenant).await.expect("the check runs"),
        "rebuilt at the head, the view is current"
    );
    let answer = view
        .serve_impact(&tenant, &the_vulnerability(&tenant))
        .await
        .expect("the answer runs");
    assert_eq!(
        answer.freshness,
        Freshness::Current,
        "a view at the head presents as current, and only then"
    );
    assert_eq!(answer.subjects.len(), 522);
    assert_eq!(answer.version, said);

    // The delta the load said is CONSUMABLE from the frontier, and the
    // consumer's watermark is explicit state: not started, then set.
    let before = view
        .consumer_watermark("risk-impact", &stream)
        .await
        .expect("the watermark");
    assert!(before.is_none(), "the consumer has not started: {before:?}");
    let (batch, stopped) = frontier
        .pending_deltas(&subscription, 0, 1_000)
        .await
        .expect("the deltas are readable");
    eprintln!(
        "HSP202 AC1: the frontier offers {} deltas after version 0, reader resumes at {stopped}",
        batch.len(),
    );
    assert!(!batch.is_empty(), "the load said deltas");
    let last = batch.last().expect("the batch is not empty").clone();
    view.advance_consumer_watermark("risk-impact", &stream, last.0, &last.1.cause)
        .await
        .expect("the watermark advances");
    let after = view
        .consumer_watermark("risk-impact", &stream)
        .await
        .expect("the watermark");
    assert_eq!(
        after,
        Some(last.0 + 1),
        "the consumer said where it is: {after:?}"
    );
}

/// AC1 — a relation delta invalidates ONLY the advisory whose route it
/// touches, a foreign account's delta invalidates nothing, and the
/// re-delivery of the same delta repeats nothing. The cost of the
/// maintenance per delta is measured for the evidence.
#[tokio::test]
async fn a_delta_invalidates_only_its_scope_and_the_replay_repeats_nothing() {
    let Some(client) = connect().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = tenant("delta");
    let namespace = format!("ns-{}", tenant.account_id());
    let graph = Arc::new(DgraphGraphStore::new(client.clone()));
    let frontier = Arc::new(
        DgraphProjectionFrontier::open(client.clone(), &namespace)
            .await
            .expect("the frontier opens"),
    );
    let view = DgraphImpactView::new(client.clone(), graph.clone(), frontier.clone());

    for index in 0..4 {
        frontier
            .apply_and_checkpoint(
                the_contains(&tenant, "evt-load", index),
                &delivery_of(
                    &format!("tenant-{}", tenant.account_id()),
                    index as u64,
                    "evt-load",
                ),
            )
            .await
            .expect("the load goes through the frontier");
    }
    let snapshot = view
        .rebuild_advisory(&tenant, &the_vulnerability(&tenant))
        .await
        .expect("the view materializes");
    assert_eq!(
        snapshot.subjects.len(),
        5,
        "four artifacts and the component"
    );

    // The delta of a relation the route used: the advisory IS
    // invalidated — by the relation identity, the evidence and the
    // endpoints it carries.
    let route_delta = RelationDelta {
        kind: RelationDeltaKind::Removed,
        tenant: tenant.clone(),
        relation: RelationType::Contains,
        from: the_artifact(&tenant, 2),
        to: the_component(&tenant),
        evidence: EvidenceId::new("ev-2"),
        cause: "evt-withdraw".to_owned(),
        observed_at: Utc::now(),
    };
    let started = Instant::now();
    let touched = view
        .invalidated_by(&route_delta)
        .await
        .expect("the lookup runs");
    let lookup_ms = started.elapsed().as_millis();
    assert_eq!(
        touched,
        vec![the_vulnerability(&tenant)],
        "the advisory whose route used the relation is invalidated: {touched:?}"
    );
    let started = Instant::now();
    let touched = view
        .apply_delta(&route_delta)
        .await
        .expect("the invalidation runs");
    let delta_ms = started.elapsed().as_millis();
    eprintln!(
        "HSP202 AC2: one delta invalidated in {delta_ms}ms (route lookup {lookup_ms}ms, then one bounded walk of {} round trips and one route write)",
        view.limits().max_round_trips,
    );
    assert_eq!(touched, vec![the_vulnerability(&tenant)]);

    // The delta of another account: NOTHING of this view moves.
    let foreign_delta = RelationDelta {
        kind: RelationDeltaKind::Added,
        tenant: Hrn::from_string("hrn:hodei:artifacts:eu-west-1:mallory:Artifact/mallory")
            .expect("an HRN"),
        relation: RelationType::Contains,
        from: the_artifact(&tenant, 0),
        to: the_component(&tenant),
        evidence: EvidenceId::new("ev-foreign"),
        cause: "evt-foreign".to_owned(),
        observed_at: Utc::now(),
    };
    let untouched = view
        .apply_delta(&foreign_delta)
        .await
        .expect("the invalidation runs");
    assert!(
        untouched.is_empty(),
        "another account's delta invalidates nothing here: {untouched:?}"
    );

    // The re-delivery: the same delta again is the same work once, and
    // the view is left the same, not doubled.
    let before = view
        .read(&tenant, &the_vulnerability(&tenant))
        .await
        .expect("the read runs")
        .expect("the view is there");
    let again = view
        .apply_delta(&route_delta)
        .await
        .expect("the re-delivery runs");
    assert_eq!(
        again,
        vec![the_vulnerability(&tenant)],
        "the re-delivery invalidates the same"
    );
    let after = view
        .read(&tenant, &the_vulnerability(&tenant))
        .await
        .expect("the read runs")
        .expect("the view is there");
    assert_eq!(
        before.subjects, after.subjects,
        "recomputing the same leaves the same"
    );
    assert_eq!(before.watermark, after.watermark);
}

/// AC1 — the retired support takes its subject out of the view, the VEX
/// statement brings its subject in, and the VEX re-assertion changes
/// nothing but the evidence: every one of them through the frontier's
/// deltas, and only their scope moves.
#[tokio::test]
async fn a_withdrawal_and_a_vex_only_reach_their_scope() {
    let Some(client) = connect().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = tenant("vex");
    let namespace = format!("ns-{}", tenant.account_id());
    let stream = format!("tenant-{}", tenant.account_id());
    let graph = Arc::new(DgraphGraphStore::new(client.clone()));
    let frontier = Arc::new(
        DgraphProjectionFrontier::open(client.clone(), &namespace)
            .await
            .expect("the frontier opens"),
    );
    let view = DgraphImpactView::new(client.clone(), graph.clone(), frontier.clone());
    let subscription = the_subscription(&tenant);

    for index in 0..3 {
        frontier
            .apply_and_checkpoint(
                the_contains(&tenant, "evt-load", index),
                &delivery_of(&stream, index as u64, "evt-load"),
            )
            .await
            .expect("the load goes through the frontier");
    }
    let before = view
        .rebuild_advisory(&tenant, &the_vulnerability(&tenant))
        .await
        .expect("the view materializes");
    assert_eq!(
        before.subjects.len(),
        4,
        "three artifacts and the component"
    );

    // The retirement goes through the graph AND the frontier: the
    // support of app-2 is withdrawn, the relation turns UNKNOWN, and
    // the frontier says its Removed delta.
    let mut position = 3u64;
    frontier
        .apply_and_checkpoint(
            the_withdrawal(&tenant, "evt-withdraw", 2),
            &delivery_of(&stream, position, "evt-withdraw"),
        )
        .await
        .expect("the retirement goes through the frontier");
    position += 1;

    // The risk consumer consumes what the frontier said, from where it
    // said it was, and the view invalidates ONLY the touched advisory.
    let (batch, _stopped) = frontier
        .pending_deltas(&subscription, 0, 1_000)
        .await
        .expect("the deltas are readable");
    let removed = batch
        .iter()
        .find(|(_, delta)| delta.kind == RelationDeltaKind::Removed)
        .expect("the retirement said its delta");
    assert_eq!(
        removed.1.from,
        the_artifact(&tenant, 2),
        "the retired support is the delta's"
    );
    let touched = view
        .apply_delta(&removed.1)
        .await
        .expect("the invalidation runs");
    assert_eq!(touched, vec![the_vulnerability(&tenant)]);

    let after = view
        .read(&tenant, &the_vulnerability(&tenant))
        .await
        .expect("the read runs")
        .expect("the view is there");
    assert_eq!(after.subjects.len(), 3, "the retired subject left the view");
    assert!(
        after
            .subjects
            .iter()
            .all(|(subject, _)| subject.as_str() != the_artifact(&tenant, 2).to_string()),
        "the retired subject is not presented as affected: {:?}",
        after.subjects
    );

    // The VEX statement: a NEW component the advisory is about. The
    // view invalidates by the endpoints of the NEW edge and the
    // subject enters — an edge the routes never knew invalidates too.
    frontier
        .apply_and_checkpoint(
            the_vex_statement(&tenant, "vex-statement-1", 9),
            &delivery_of(&stream, position, "vex-statement-1"),
        )
        .await
        .expect("the VEX goes through the frontier");
    position += 1;
    let (batch, _stopped) = frontier
        .pending_deltas(&subscription, 0, 1_000)
        .await
        .expect("the deltas are readable");
    let mut vex_touched: Vec<Hrn> = Vec::new();
    for (seq, delta) in &batch {
        let hit = view
            .apply_delta(delta)
            .await
            .expect("the invalidation runs");
        assert_eq!(
            hit,
            vec![the_vulnerability(&tenant)],
            "the VEX delta touches the advisory"
        );
        vex_touched = hit;
        view.advance_consumer_watermark("risk-impact", &stream, *seq, &delta.cause)
            .await
            .expect("the watermark advances");
    }
    assert_eq!(vex_touched, vec![the_vulnerability(&tenant)]);

    let with_vex = view
        .read(&tenant, &the_vulnerability(&tenant))
        .await
        .expect("the read runs")
        .expect("the view is there");
    assert_eq!(
        with_vex.subjects.len(),
        5,
        "the VEX subject and its artifact entered: {:?}",
        with_vex.subjects
    );
    assert!(
        with_vex
            .subjects
            .iter()
            .any(|(subject, depth)| subject == &the_component(&tenant).to_string() && *depth == 0),
        "the VEX component is a depth-zero subject"
    );
    assert!(
        with_vex
            .subjects
            .iter()
            .any(
                |(subject, depth)| subject.as_str() == the_artifact(&tenant, 9).to_string()
                    && *depth == 1
            ),
        "the artifact that holds the VEX component is at depth one"
    );

    // The VEX re-assertion: the SAME relation, a NEW evidence. The
    // advisory invalidates by its route, and the subjects stay.
    frontier
        .apply_and_checkpoint(
            the_vex_reassert(&tenant, "vex-reassert-1", 9),
            &delivery_of(&stream, position, "vex-reassert-1"),
        )
        .await
        .expect("the re-assertion goes through the frontier");
    let said = view.said_version(&tenant).await.expect("the version");
    let (batch, _stopped) = frontier
        .pending_deltas(&subscription, 0, 1_000)
        .await
        .expect("the deltas are readable");
    let changed = batch
        .iter()
        .find(|(_, delta)| delta.kind == RelationDeltaKind::SupportChanged)
        .expect("the re-assertion said its SupportChanged delta");
    let touched = view
        .apply_delta(&changed.1)
        .await
        .expect("the invalidation runs");
    assert_eq!(touched, vec![the_vulnerability(&tenant)]);
    let rebuilt = view
        .read(&tenant, &the_vulnerability(&tenant))
        .await
        .expect("the read runs")
        .expect("the view is there");
    assert_eq!(
        rebuilt.subjects, with_vex.subjects,
        "a re-assertion changes no subject"
    );
    assert_eq!(
        rebuilt.watermark, said,
        "the view is complete up to the version said"
    );
}

/// AC2 — the lag is said, never hidden: a view left behind answers
/// from the bounded walk of NOW with the watermark it substituted, and
/// the consumer resumes from the watermark the engine stores for it.
#[tokio::test]
async fn the_lag_is_said_and_the_consumer_resumes_where_it_said_it_was() {
    let Some(client) = connect().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = tenant("lag");
    let namespace = format!("ns-{}", tenant.account_id());
    let stream = format!("tenant-{}", tenant.account_id());
    let graph = Arc::new(DgraphGraphStore::new(client.clone()));
    let frontier = Arc::new(
        DgraphProjectionFrontier::open(client.clone(), &namespace)
            .await
            .expect("the frontier opens"),
    );
    let view = DgraphImpactView::new(client.clone(), graph.clone(), frontier.clone());
    let subscription = the_subscription(&tenant);

    frontier
        .apply_and_checkpoint(
            the_contains(&tenant, "evt-load", 0),
            &delivery_of(&stream, 0, "evt-load"),
        )
        .await
        .expect("the load goes through the frontier");
    view.rebuild_advisory(&tenant, &the_vulnerability(&tenant))
        .await
        .expect("the view materializes");
    assert!(
        view.is_current(&tenant).await.expect("the check runs"),
        "a view built at the head is current"
    );

    // The graph moves on and the view does NOT consume it: there is
    // lag, and the view says so.
    frontier
        .apply_and_checkpoint(
            the_contains(&tenant, "evt-load", 1),
            &delivery_of(&stream, 1, "evt-load"),
        )
        .await
        .expect("the new support goes through the frontier");
    let said = view.said_version(&tenant).await.expect("the version");
    assert!(
        !view.is_current(&tenant).await.expect("the check runs"),
        "there is lag, and the view does not pretend otherwise"
    );
    let answer = view
        .serve_impact(&tenant, &the_vulnerability(&tenant))
        .await
        .expect("the answer runs");
    match &answer.freshness {
        Freshness::Authoritative { view_watermark } => {
            assert!(
                *view_watermark < said,
                "the lag is said: {view_watermark} < {said}"
            );
        }
        other => panic!("a view left behind is not presented as current: {other:?}"),
    }
    assert_eq!(
        answer.version, said,
        "the answer is complete up to the version said"
    );
    assert!(
        answer
            .subjects
            .iter()
            .any(|subject| subject.subject.as_str() == the_artifact(&tenant, 1).to_string()),
        "the fallback says what the walk says NOW, with the new subject: {:?}",
        answer.subjects
    );

    // The consumer resumes from the watermark the engine stores for
    // it, closes the lag, and the view is current again.
    let (batch, stopped) = frontier
        .pending_deltas(&subscription, 0, 1_000)
        .await
        .expect("the deltas are readable");
    assert!(!batch.is_empty());
    for (seq, delta) in &batch {
        view.apply_delta(delta)
            .await
            .expect("the invalidation runs");
        view.advance_consumer_watermark("risk-impact", &stream, *seq, &delta.cause)
            .await
            .expect("the watermark advances");
    }
    let where_it_is = view
        .consumer_watermark("risk-impact", &stream)
        .await
        .expect("the watermark")
        .expect("the consumer started");
    assert!(
        where_it_is >= stopped,
        "the consumer is at or past the version it read: {where_it_is} >= {stopped}"
    );
    assert!(
        view.is_current(&tenant).await.expect("the check runs"),
        "the lag closed, the view is current"
    );
    let answer = view
        .serve_impact(&tenant, &the_vulnerability(&tenant))
        .await
        .expect("the answer runs");
    assert_eq!(answer.freshness, Freshness::Current);

    // The restart: a fresh process reads the SAME watermark from the
    // engine and resumes there — no re-processing from zero, no
    // guessing.
    let resumed = DgraphProjectionFrontier::open(client.clone(), &namespace)
        .await
        .expect("the frontier opens again");
    let resumed_at = resumed
        .checkpoint_position("risk-impact", &stream)
        .await
        .expect("the checkpoint")
        .expect("the consumer left its watermark");
    assert_eq!(
        resumed_at, where_it_is,
        "a restart resumes where it said it was"
    );

    // The re-delivery of the LAST watermark advance: the frontier
    // answers with the committed receipt and writes nothing — the
    // once-only contract of the watermark too.
    let last = batch.last().expect("the batch is not empty").clone();
    let receipt = view
        .advance_consumer_watermark("risk-impact", &stream, last.0, &last.1.cause)
        .await
        .expect("the re-delivery answers");
    assert!(
        receipt.replayed,
        "the same watermark advance is replayed, not written again"
    );
    assert_eq!(
        receipt.checkpoint, where_it_is,
        "the checkpoint does not regress on a re-delivery"
    );

    // And a tenant that never materialized anything is not current:
    // there is no view to present as anything.
    let other = Hrn::from_string(&format!(
        "hrn:hodei:artifacts:eu-west-1:itnobody{}:Artifact/hsp202",
        &nonce()[8..]
    ))
    .expect("an HRN");
    assert!(
        !view.is_current(&other).await.expect("the check runs"),
        "without a view there is no currency"
    );
    assert!(
        view.read(&other, &the_vulnerability(&tenant))
            .await
            .expect("the read runs")
            .is_none(),
        "without a view there is no stale answer to disguise"
    );
}

/// AC2 — a walk that hit a bound is REFUSED: a partial answer is never
/// materialized as complete, never served as the authoritative one,
/// and the view the limits could not rebuild stays exactly as it was.
#[tokio::test]
async fn a_walk_that_hits_its_bounds_is_refused_not_best_effort() {
    let Some(client) = connect().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = tenant("bounds");
    let namespace = format!("ns-{}", tenant.account_id());
    let graph = Arc::new(DgraphGraphStore::new(client.clone()));
    let frontier = Arc::new(
        DgraphProjectionFrontier::open(client.clone(), &namespace)
            .await
            .expect("the frontier opens"),
    );
    let view = DgraphImpactView::new(client.clone(), graph.clone(), frontier.clone());

    for index in 0..2 {
        frontier
            .apply_and_checkpoint(
                the_contains(&tenant, "evt-load", index),
                &delivery_of(
                    &format!("tenant-{}", tenant.account_id()),
                    index as u64,
                    "evt-load",
                ),
            )
            .await
            .expect("the load goes through the frontier");
    }
    let snapshot = view
        .rebuild_advisory(&tenant, &the_vulnerability(&tenant))
        .await
        .expect("the view materializes");
    assert_eq!(
        snapshot.subjects.len(),
        3,
        "two artifacts and the component"
    );

    // The same view, under bounds no walk can satisfy: the rebuild
    // refuses, and the view it could not rebuild is untouched.
    let strict = DgraphImpactView::new(client.clone(), graph.clone(), frontier.clone())
        .with_limits(GraphReadLimits {
            max_depth: 0,
            max_nodes: 1,
            max_edges: 1,
            max_round_trips: 1,
        });
    let refused = strict
        .rebuild_advisory(&tenant, &the_vulnerability(&tenant))
        .await
        .expect_err("a bound walk is refused");
    eprintln!("HSP202 AC2: the bounded rebuild was refused: {refused}");
    let untouched = view
        .read(&tenant, &the_vulnerability(&tenant))
        .await
        .expect("the read runs")
        .expect("the view is there");
    assert_eq!(
        untouched.subjects, snapshot.subjects,
        "the refusal changed nothing"
    );

    // Serving through the strict view: a CURRENT route is served as it
    // is — reading the stored view needs no walk — and the strict
    // bounds never make a valid answer lie about itself.
    let served = strict
        .serve_impact(&tenant, &the_vulnerability(&tenant))
        .await
        .expect("a current route is served without a walk");
    assert_eq!(served.freshness, Freshness::Current);

    // But the moment the view needs to WALK — the graph moved on and
    // the view is stale — the strict bounds refuse: the fallback says
    // the walk cannot answer whole instead of answering partially.
    frontier
        .apply_and_checkpoint(
            the_contains(&tenant, "evt-late", 7),
            &delivery_of(&format!("tenant-{}", tenant.account_id()), 2, "evt-late"),
        )
        .await
        .expect("the late support goes through the frontier");
    let error = strict
        .serve_impact(&tenant, &the_vulnerability(&tenant))
        .await
        .expect_err("a partial fallback is not an answer");
    assert!(
        matches!(
            error,
            hodei_risk_storage::impact_view::ImpactReadError::Unavailable(_)
        ),
        "the bound is said as unavailability, never as an empty answer: {error:?}"
    );

    // And the same stale moment, under the probe bounds: the fallback
    // walks WHOLE and says the lag it substituted.
    let answer = view
        .serve_impact(&tenant, &the_vulnerability(&tenant))
        .await
        .expect("the answer runs");
    assert!(
        matches!(answer.freshness, Freshness::Authoritative { .. }),
        "the stale view answers from the walk of NOW: {:?}",
        answer.freshness
    );
    assert!(
        answer
            .subjects
            .iter()
            .any(|subject| subject.subject.as_str() == the_artifact(&tenant, 7).to_string()),
        "the fallback reaches the new subject"
    );

    // And the advisory of another account is a closed door through the
    // native view too: a mismatch is an error, not an empty answer.
    let foreign =
        Hrn::from_string("hrn:hodei:artifacts:eu-west-1:mallory:Vulnerability/GHSA-view-0001")
            .expect("an HRN");
    let error = view
        .serve_impact(&tenant, &foreign)
        .await
        .expect_err("the door is closed");
    assert!(
        matches!(
            error,
            hodei_risk_storage::impact_view::ImpactReadError::TenantMismatch { .. }
        ),
        "the mismatch is said as such: {error:?}"
    );
}

async fn reference_expand_step(
    graph: &DgraphGraphStore,
    tenant: &Hrn,
    budget: &mut WalkBudget,
    keys: &[String],
    types: &[RelationType],
    forward: bool,
) -> Result<Vec<GraphRelation>, String> {
    budget.round_trip();
    let first = budget.edges_remaining() + 1;
    let (relations, far) = graph
        .expand_frontier(tenant, keys, types, forward, first)
        .await
        .map_err(|error| error.to_string())?;
    budget.admit_edges(relations.len());
    budget.admit_nodes(far.len());
    Ok(relations)
}

/// Reference step-by-step traversal built directly on
/// `DgraphGraphStore::expand_frontier`. Kept in the test binary so parity
/// tests can verify `blast_radius_dgraph` against the unoptimized hop-by-hop
/// semantics across multi-level dependencies, cycles, deployments, filters and
/// bounds.
async fn reference_blast_radius_dgraph(
    graph: &DgraphGraphStore,
    tenant: &Hrn,
    vulnerability: &Hrn,
    limits: &GraphReadLimits,
) -> Result<BlastRadius, String> {
    let mut budget = WalkBudget::new(*limits);

    let vuln_key = DgraphGraphStore::node_key(&tenant.to_string(), &vulnerability.to_string());
    let affected_rows = reference_expand_step(
        graph,
        tenant,
        &mut budget,
        &[vuln_key],
        &[RelationType::AffectedBy],
        false,
    )
    .await?;
    let mut affected: Vec<Hrn> = Vec::new();
    let mut affected_components: BTreeSet<String> = BTreeSet::new();
    for row in &affected_rows {
        if let Some(hrn) = Hrn::from_string(&row.from.to_string()) {
            affected.push(hrn);
        }
        affected_components.insert(row.from.to_string());
    }

    let mut containers: BTreeMap<String, Vec<Hrn>> = BTreeMap::new();
    let mut levels: BTreeMap<String, usize> = BTreeMap::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut level: Vec<Hrn> = affected.clone();
    let mut depth = 0usize;
    for node in &affected {
        levels.insert(node.to_string(), 0);
    }

    while !level.is_empty() {
        if !budget.may_expand() {
            budget.leave_frontier(level.len());
            break;
        }
        budget.hop();
        let asked_keys: Vec<String> = level
            .iter()
            .map(|n| DgraphGraphStore::node_key(&tenant.to_string(), &n.to_string()))
            .collect();
        let rows = reference_expand_step(
            graph,
            tenant,
            &mut budget,
            &asked_keys,
            &[RelationType::Contains, RelationType::DependsOn],
            false,
        )
        .await?;
        let mut containers_of: Vec<Hrn> = Vec::new();
        let mut next_level: Vec<Hrn> = Vec::new();
        for row in &rows {
            if row.relation == RelationType::Contains {
                containers_of.push(row.from.clone());
            }
        }
        for row in &rows {
            if row.relation == RelationType::DependsOn {
                let key = row.from.to_string();
                if seen.insert(key.clone()) {
                    levels.insert(key, depth + 1);
                    next_level.push(row.from.clone());
                }
            }
        }
        for node in &level {
            let owner = node.to_string();
            for container in &containers_of {
                if container == node {
                    continue;
                }
                containers
                    .entry(owner.clone())
                    .or_default()
                    .push(container.clone());
            }
        }
        level = next_level;
        depth += 1;
    }

    let mut artefact_ids: BTreeSet<String> = BTreeSet::new();
    for artefact in containers.values().flatten() {
        artefact_ids.insert(artefact.to_string());
    }
    let mut artifacts: BTreeMap<String, usize> = BTreeMap::new();
    for artefact in &artefact_ids {
        artifacts.insert(artefact.clone(), usize::MAX);
    }
    for (component, owners) in &containers {
        let component_level = levels.get(component).copied().unwrap_or(0);
        for owner in owners {
            if let Some(entry) = artifacts.get_mut(&owner.to_string()) {
                *entry = (*entry).min(component_level + 1);
            }
        }
    }

    let mut deployments: BTreeSet<String> = BTreeSet::new();
    if !artefact_ids.is_empty() {
        let deployed_keys: Vec<String> = artefact_ids
            .iter()
            .map(|id| DgraphGraphStore::node_key(&tenant.to_string(), id))
            .collect();
        let deployment_rows = reference_expand_step(
            graph,
            tenant,
            &mut budget,
            &deployed_keys,
            &[RelationType::DeployedAs],
            true,
        )
        .await?;
        for row in &deployment_rows {
            deployments.insert(row.to.to_string());
        }
    }

    let trace = budget.trace();
    if trace.incomplete {
        return Err(format!("incomplete: {:?}", trace.reasons));
    }

    let affected_deployments: Vec<String> = deployments.into_iter().collect();
    let depths: Vec<SubjectDepth> = artifacts
        .iter()
        .map(|(subject, depth)| SubjectDepth {
            subject: subject.clone(),
            depth: if *depth == usize::MAX { 1 } else { *depth },
            deployments: affected_deployments.clone(),
        })
        .collect();

    Ok(BlastRadius {
        affected_subjects: artifacts.keys().cloned().collect(),
        affected_deployments,
        affected_components: affected_components.into_iter().collect(),
        depths,
    })
}

/// Nearest-rank percentile over sorted durations (1-based `ceil(p * N)`).
fn nearest_rank_p95(samples: &[Duration]) -> Duration {
    assert!(!samples.is_empty(), "samples must not be empty");
    let mut sorted = samples.to_vec();
    sorted.sort();
    let rank = ((sorted.len() as f64) * 0.95).ceil() as usize;
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

/// Parity: `blast_radius_dgraph` matches the reference hop-by-hop traversal
/// across multi-level dependencies, diamond shared dependencies, cycles,
/// deployments across levels, withdrawn edges and cross-tenant data.
#[tokio::test]
async fn blast_radius_dgraph_matches_reference_across_multilevel_cycles_and_deployments() {
    let Some(client) = connect().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = tenant("parity");
    let foreign = self::tenant("foreign");
    let graph = DgraphGraphStore::new(client.clone());

    let vuln = hrn_of(&tenant, "Vulnerability", "GHSA-parity-0001");
    let c0 = hrn_of(&tenant, "Component", "lib-core");
    let c_mid_a = hrn_of(&tenant, "Component", "lib-mid-a");
    let c_mid_b = hrn_of(&tenant, "Component", "lib-mid-b");
    let c_top = hrn_of(&tenant, "Component", "lib-top");
    let c_cyc_a = hrn_of(&tenant, "Component", "lib-cyc-a");
    let c_cyc_b = hrn_of(&tenant, "Component", "lib-cyc-b");
    let c_withdrawn = hrn_of(&tenant, "Component", "lib-withdrawn");

    let app_direct = hrn_of(&tenant, "Artifact", "app-direct");
    let app_mid = hrn_of(&tenant, "Artifact", "app-mid");
    let app_top = hrn_of(&tenant, "Artifact", "app-top");
    let app_shared = hrn_of(&tenant, "Artifact", "app-shared");
    let app_cyc = hrn_of(&tenant, "Artifact", "app-cyc");
    let app_withdrawn = hrn_of(&tenant, "Artifact", "app-withdrawn");

    let dep_prod = hrn_of(&tenant, "Deployment", "prod");
    let dep_staging = hrn_of(&tenant, "Deployment", "staging");
    let dep_withdrawn = hrn_of(&tenant, "Deployment", "canary-retired");

    let ev = EvidenceId::new("ev-parity");
    let ev_retire = EvidenceId::new("ev-parity-retire");

    let changes = GraphChangeSet::empty()
        .with_cause("evt-parity-seed")
        .with_node(node(&tenant, NodeKind::Vulnerability, "GHSA-parity-0001"))
        .with_node(node(&tenant, NodeKind::Component, "lib-core"))
        .with_node(node(&tenant, NodeKind::Component, "lib-mid-a"))
        .with_node(node(&tenant, NodeKind::Component, "lib-mid-b"))
        .with_node(node(&tenant, NodeKind::Component, "lib-top"))
        .with_node(node(&tenant, NodeKind::Component, "lib-cyc-a"))
        .with_node(node(&tenant, NodeKind::Component, "lib-cyc-b"))
        .with_node(node(&tenant, NodeKind::Component, "lib-withdrawn"))
        .with_node(node(&tenant, NodeKind::Artifact, "app-direct"))
        .with_node(node(&tenant, NodeKind::Artifact, "app-mid"))
        .with_node(node(&tenant, NodeKind::Artifact, "app-top"))
        .with_node(node(&tenant, NodeKind::Artifact, "app-shared"))
        .with_node(node(&tenant, NodeKind::Artifact, "app-cyc"))
        .with_node(node(&tenant, NodeKind::Artifact, "app-withdrawn"))
        .with_node(node(&tenant, NodeKind::Deployment, "prod"))
        .with_node(node(&tenant, NodeKind::Deployment, "staging"))
        .with_node(node(&tenant, NodeKind::Deployment, "canary-retired"))
        .with_node(node(&tenant, NodeKind::Evidence, "ev-parity"))
        .with_node(node(&tenant, NodeKind::Evidence, "ev-parity-retire"))
        // Level 0 AffectedBy (one live, one to be withdrawn)
        .with_relation(GraphRelation::new(
            RelationType::AffectedBy,
            c0.clone(),
            vuln.clone(),
            tenant.clone(),
            ev.clone(),
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::AffectedBy,
            c_withdrawn.clone(),
            vuln.clone(),
            tenant.clone(),
            ev_retire.clone(),
            Utc::now(),
        ))
        // Diamond multi-level DependsOn: c0 <- c_mid_a, c_mid_b <- c_top
        .with_relation(GraphRelation::new(
            RelationType::DependsOn,
            c_mid_a.clone(),
            c0.clone(),
            tenant.clone(),
            ev.clone(),
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::DependsOn,
            c_mid_b.clone(),
            c0.clone(),
            tenant.clone(),
            ev.clone(),
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::DependsOn,
            c_top.clone(),
            c_mid_a.clone(),
            tenant.clone(),
            ev.clone(),
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::DependsOn,
            c_top.clone(),
            c_mid_b.clone(),
            tenant.clone(),
            ev.clone(),
            Utc::now(),
        ))
        // Cycle: c0 <- c_cyc_a <-> c_cyc_b
        .with_relation(GraphRelation::new(
            RelationType::DependsOn,
            c_cyc_a.clone(),
            c0.clone(),
            tenant.clone(),
            ev.clone(),
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::DependsOn,
            c_cyc_b.clone(),
            c_cyc_a.clone(),
            tenant.clone(),
            ev.clone(),
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::DependsOn,
            c_cyc_a.clone(),
            c_cyc_b.clone(),
            tenant.clone(),
            ev.clone(),
            Utc::now(),
        ))
        // Contains across levels, including shared artifact at depth 1 and depth 3
        .with_relation(GraphRelation::new(
            RelationType::Contains,
            app_direct.clone(),
            c0.clone(),
            tenant.clone(),
            ev.clone(),
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::Contains,
            app_mid.clone(),
            c_mid_a.clone(),
            tenant.clone(),
            ev.clone(),
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::Contains,
            app_top.clone(),
            c_top.clone(),
            tenant.clone(),
            ev.clone(),
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::Contains,
            app_shared.clone(),
            c0.clone(),
            tenant.clone(),
            ev.clone(),
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::Contains,
            app_shared.clone(),
            c_top.clone(),
            tenant.clone(),
            ev.clone(),
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::Contains,
            app_cyc.clone(),
            c_cyc_b.clone(),
            tenant.clone(),
            ev.clone(),
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::Contains,
            app_withdrawn.clone(),
            c0.clone(),
            tenant.clone(),
            ev_retire.clone(),
            Utc::now(),
        ))
        // Deployments across levels (multiple + shared + one to be withdrawn)
        .with_relation(GraphRelation::new(
            RelationType::DeployedAs,
            app_direct.clone(),
            dep_prod.clone(),
            tenant.clone(),
            ev.clone(),
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::DeployedAs,
            app_direct.clone(),
            dep_staging.clone(),
            tenant.clone(),
            ev.clone(),
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::DeployedAs,
            app_top.clone(),
            dep_prod.clone(),
            tenant.clone(),
            ev.clone(),
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::DeployedAs,
            app_mid.clone(),
            dep_withdrawn.clone(),
            tenant.clone(),
            ev_retire.clone(),
            Utc::now(),
        ));
    graph.apply(changes).await.expect("parity graph seeds");

    // Withdraw one AffectedBy, one Contains and one DeployedAs so status=unknown is exercised.
    let withdrawals = GraphChangeSet::empty()
        .with_cause("evt-parity-withdraw")
        .with_withdrawal(GraphRelationWithdrawal::new(
            RelationType::AffectedBy,
            c_withdrawn,
            vuln.clone(),
            tenant.clone(),
            ev_retire.clone(),
            Utc::now(),
        ))
        .with_withdrawal(GraphRelationWithdrawal::new(
            RelationType::Contains,
            app_withdrawn,
            c0,
            tenant.clone(),
            ev_retire.clone(),
            Utc::now(),
        ))
        .with_withdrawal(GraphRelationWithdrawal::new(
            RelationType::DeployedAs,
            app_mid,
            dep_withdrawn,
            tenant.clone(),
            ev_retire,
            Utc::now(),
        ));
    graph
        .apply(withdrawals)
        .await
        .expect("parity withdrawals apply");

    // Foreign tenant with identical resource names must never leak.
    let foreign_vuln = hrn_of(&foreign, "Vulnerability", "GHSA-parity-0001");
    let foreign_comp = hrn_of(&foreign, "Component", "lib-core");
    let foreign_art = hrn_of(&foreign, "Artifact", "app-foreign");
    let foreign_dep = hrn_of(&foreign, "Deployment", "foreign-prod");
    let foreign_ev = EvidenceId::new("ev-foreign");
    graph
        .apply(
            GraphChangeSet::empty()
                .with_cause("evt-foreign-seed")
                .with_node(node(&foreign, NodeKind::Vulnerability, "GHSA-parity-0001"))
                .with_node(node(&foreign, NodeKind::Component, "lib-core"))
                .with_node(node(&foreign, NodeKind::Artifact, "app-foreign"))
                .with_node(node(&foreign, NodeKind::Deployment, "foreign-prod"))
                .with_node(node(&foreign, NodeKind::Evidence, "ev-foreign"))
                .with_relation(GraphRelation::new(
                    RelationType::AffectedBy,
                    foreign_comp.clone(),
                    foreign_vuln.clone(),
                    foreign.clone(),
                    foreign_ev.clone(),
                    Utc::now(),
                ))
                .with_relation(GraphRelation::new(
                    RelationType::Contains,
                    foreign_art.clone(),
                    foreign_comp,
                    foreign.clone(),
                    foreign_ev.clone(),
                    Utc::now(),
                ))
                .with_relation(GraphRelation::new(
                    RelationType::DeployedAs,
                    foreign_art,
                    foreign_dep,
                    foreign.clone(),
                    foreign_ev,
                    Utc::now(),
                )),
        )
        .await
        .expect("foreign graph seeds");

    let limits = GraphReadLimits::probe();
    let expected = reference_blast_radius_dgraph(&graph, &tenant, &vuln, &limits)
        .await
        .expect("reference traversal succeeds");
    let actual = blast_radius_dgraph(&graph, &tenant, &vuln, &limits)
        .await
        .expect("blast_radius_dgraph succeeds");

    assert_eq!(actual, expected, "parity with reference traversal");
    assert_eq!(actual.affected_components.len(), 1);
    assert_eq!(actual.affected_subjects.len(), 5);
    assert_eq!(
        actual.affected_deployments,
        vec![dep_prod.to_string(), dep_staging.to_string()]
    );
    let shared_depth = actual
        .depths
        .iter()
        .find(|d| d.subject == app_shared.to_string())
        .expect("shared artifact present")
        .depth;
    assert_eq!(shared_depth, 1, "minimum depth wins for shared artifact");

    // Cross-tenant isolation: querying foreign advisory under tenant returns empty radius.
    let cross_actual = blast_radius_dgraph(&graph, &tenant, &foreign_vuln, &limits)
        .await
        .expect("cross-tenant query answers empty");
    let cross_expected = reference_blast_radius_dgraph(&graph, &tenant, &foreign_vuln, &limits)
        .await
        .expect("reference cross-tenant answers empty");
    assert_eq!(cross_actual, cross_expected);
    assert!(cross_actual.affected_subjects.is_empty());
    assert!(cross_actual.affected_components.is_empty());
    assert!(cross_actual.affected_deployments.is_empty());
}

/// Parity and fail-closed budget enforcement: exact limits pass and match the
/// reference traversal, while one-over-budget on edges, nodes, depth or
/// round-trips is always refused.
#[tokio::test]
async fn blast_radius_dgraph_enforces_limits_and_one_over_budget_fail_closed() {
    let Some(client) = connect().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = tenant("budget");
    let graph = DgraphGraphStore::new(client.clone());

    let vuln = hrn_of(&tenant, "Vulnerability", "GHSA-budget-0001");
    let c0 = hrn_of(&tenant, "Component", "lib-0");
    let c1 = hrn_of(&tenant, "Component", "lib-1");
    let a0 = hrn_of(&tenant, "Artifact", "app-0");
    let a1 = hrn_of(&tenant, "Artifact", "app-1");
    let a2 = hrn_of(&tenant, "Artifact", "app-2");
    let d0 = hrn_of(&tenant, "Deployment", "prod");
    let d1 = hrn_of(&tenant, "Deployment", "staging");
    let ev = EvidenceId::new("ev-budget");

    // 7 edges, 7 far nodes, 2 hops:
    //   AffectedBy: 1 (c0 -> vuln)
    //   Level 0:    3 (a0 -> c0, a1 -> c0, c1 -> c0)
    //   Level 1:    1 (a2 -> c1)
    //   DeployedAs: 2 (a0 -> d0, a2 -> d1)
    graph
        .apply(
            GraphChangeSet::empty()
                .with_cause("evt-budget-seed")
                .with_node(node(&tenant, NodeKind::Vulnerability, "GHSA-budget-0001"))
                .with_node(node(&tenant, NodeKind::Component, "lib-0"))
                .with_node(node(&tenant, NodeKind::Component, "lib-1"))
                .with_node(node(&tenant, NodeKind::Artifact, "app-0"))
                .with_node(node(&tenant, NodeKind::Artifact, "app-1"))
                .with_node(node(&tenant, NodeKind::Artifact, "app-2"))
                .with_node(node(&tenant, NodeKind::Deployment, "prod"))
                .with_node(node(&tenant, NodeKind::Deployment, "staging"))
                .with_node(node(&tenant, NodeKind::Evidence, "ev-budget"))
                .with_relation(GraphRelation::new(
                    RelationType::AffectedBy,
                    c0.clone(),
                    vuln.clone(),
                    tenant.clone(),
                    ev.clone(),
                    Utc::now(),
                ))
                .with_relation(GraphRelation::new(
                    RelationType::Contains,
                    a0.clone(),
                    c0.clone(),
                    tenant.clone(),
                    ev.clone(),
                    Utc::now(),
                ))
                .with_relation(GraphRelation::new(
                    RelationType::Contains,
                    a1.clone(),
                    c0.clone(),
                    tenant.clone(),
                    ev.clone(),
                    Utc::now(),
                ))
                .with_relation(GraphRelation::new(
                    RelationType::DependsOn,
                    c1.clone(),
                    c0.clone(),
                    tenant.clone(),
                    ev.clone(),
                    Utc::now(),
                ))
                .with_relation(GraphRelation::new(
                    RelationType::Contains,
                    a2.clone(),
                    c1.clone(),
                    tenant.clone(),
                    ev.clone(),
                    Utc::now(),
                ))
                .with_relation(GraphRelation::new(
                    RelationType::DeployedAs,
                    a0,
                    d0,
                    tenant.clone(),
                    ev.clone(),
                    Utc::now(),
                ))
                .with_relation(GraphRelation::new(
                    RelationType::DeployedAs,
                    a2,
                    d1,
                    tenant.clone(),
                    ev,
                    Utc::now(),
                )),
        )
        .await
        .expect("budget graph seeds");

    let exact_limits = GraphReadLimits {
        max_depth: 2,
        max_nodes: 7,
        max_edges: 7,
        max_round_trips: 16,
    };
    let expected = reference_blast_radius_dgraph(&graph, &tenant, &vuln, &exact_limits)
        .await
        .expect("reference succeeds at exact limits");
    let actual = blast_radius_dgraph(&graph, &tenant, &vuln, &exact_limits)
        .await
        .expect("blast_radius_dgraph succeeds at exact limits");
    assert_eq!(actual, expected, "exact limits match reference");

    // One-over-budget on edges (limit 6 vs 7 edges).
    let edge_over = GraphReadLimits {
        max_edges: 6,
        ..exact_limits
    };
    assert!(
        blast_radius_dgraph(&graph, &tenant, &vuln, &edge_over)
            .await
            .is_err(),
        "one-over-budget edges must be refused fail-closed"
    );

    // One-over-budget on nodes (limit 6 vs 7 far nodes).
    let node_over = GraphReadLimits {
        max_nodes: 6,
        ..exact_limits
    };
    assert!(
        blast_radius_dgraph(&graph, &tenant, &vuln, &node_over)
            .await
            .is_err(),
        "one-over-budget nodes must be refused fail-closed"
    );

    // One-under on depth (limit 1 vs 2 hops).
    let depth_over = GraphReadLimits {
        max_depth: 1,
        ..exact_limits
    };
    assert!(
        blast_radius_dgraph(&graph, &tenant, &vuln, &depth_over)
            .await
            .is_err(),
        "one-under depth must be refused fail-closed"
    );

    // Round-trip cap hit on first trip.
    let rt_one = GraphReadLimits {
        max_round_trips: 1,
        ..exact_limits
    };
    assert!(
        blast_radius_dgraph(&graph, &tenant, &vuln, &rt_one)
            .await
            .is_err(),
        "max_round_trips=1 must be refused fail-closed"
    );

    // Single-level graph (no DependsOn) with DeployedAs: exact 5 edges / 5 nodes
    // vs one-over-budget at 4 edges / 4 nodes (overflow occurs on DeployedAs).
    let vuln_flat = hrn_of(&tenant, "Vulnerability", "GHSA-budget-flat");
    let c_flat = hrn_of(&tenant, "Component", "lib-flat");
    let f0 = hrn_of(&tenant, "Artifact", "flat-0");
    let f1 = hrn_of(&tenant, "Artifact", "flat-1");
    let f2 = hrn_of(&tenant, "Artifact", "flat-2");
    let d_flat = hrn_of(&tenant, "Deployment", "flat-prod");
    let ev_flat = EvidenceId::new("ev-budget-flat");
    graph
        .apply(
            GraphChangeSet::empty()
                .with_cause("evt-budget-flat")
                .with_node(node(&tenant, NodeKind::Vulnerability, "GHSA-budget-flat"))
                .with_node(node(&tenant, NodeKind::Component, "lib-flat"))
                .with_node(node(&tenant, NodeKind::Artifact, "flat-0"))
                .with_node(node(&tenant, NodeKind::Artifact, "flat-1"))
                .with_node(node(&tenant, NodeKind::Artifact, "flat-2"))
                .with_node(node(&tenant, NodeKind::Deployment, "flat-prod"))
                .with_node(node(&tenant, NodeKind::Evidence, "ev-budget-flat"))
                .with_relation(GraphRelation::new(
                    RelationType::AffectedBy,
                    c_flat.clone(),
                    vuln_flat.clone(),
                    tenant.clone(),
                    ev_flat.clone(),
                    Utc::now(),
                ))
                .with_relation(GraphRelation::new(
                    RelationType::Contains,
                    f0.clone(),
                    c_flat.clone(),
                    tenant.clone(),
                    ev_flat.clone(),
                    Utc::now(),
                ))
                .with_relation(GraphRelation::new(
                    RelationType::Contains,
                    f1,
                    c_flat.clone(),
                    tenant.clone(),
                    ev_flat.clone(),
                    Utc::now(),
                ))
                .with_relation(GraphRelation::new(
                    RelationType::Contains,
                    f2,
                    c_flat,
                    tenant.clone(),
                    ev_flat.clone(),
                    Utc::now(),
                ))
                .with_relation(GraphRelation::new(
                    RelationType::DeployedAs,
                    f0,
                    d_flat,
                    tenant.clone(),
                    ev_flat,
                    Utc::now(),
                )),
        )
        .await
        .expect("flat budget graph seeds");

    let flat_exact = GraphReadLimits {
        max_depth: 1,
        max_nodes: 5,
        max_edges: 5,
        max_round_trips: 16,
    };
    let flat_expected = reference_blast_radius_dgraph(&graph, &tenant, &vuln_flat, &flat_exact)
        .await
        .expect("reference flat succeeds at exact limits");
    let flat_actual = blast_radius_dgraph(&graph, &tenant, &vuln_flat, &flat_exact)
        .await
        .expect("flat blast_radius_dgraph succeeds at exact limits");
    assert_eq!(flat_actual, flat_expected);

    for (label, bad_limits) in [
        (
            "flat-depth-0",
            GraphReadLimits {
                max_depth: 0,
                ..flat_exact
            },
        ),
        (
            "flat-edges-4",
            GraphReadLimits {
                max_edges: 4,
                ..flat_exact
            },
        ),
        (
            "flat-nodes-4",
            GraphReadLimits {
                max_nodes: 4,
                ..flat_exact
            },
        ),
        (
            "flat-edges-3",
            GraphReadLimits {
                max_edges: 3,
                ..flat_exact
            },
        ),
        (
            "flat-rt-1",
            GraphReadLimits {
                max_round_trips: 1,
                ..flat_exact
            },
        ),
    ] {
        assert!(
            blast_radius_dgraph(&graph, &tenant, &vuln_flat, &bad_limits)
                .await
                .is_err(),
            "{label} must be refused fail-closed"
        );
    }
}

/// HSP-318 AC2 — direct `blast_radius_dgraph` SLO on the 521-artifact
/// reference fixture (watermark 522): warmup + 20 measured samples, p95 <= 50 ms.
#[tokio::test]
async fn the_dgraph_blast_radius_meets_the_reference_p95_slo() {
    let Some(client) = connect().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = tenant("slo521");
    let namespace = format!("ns-{}", tenant.account_id());
    let stream = format!("tenant-{}", tenant.account_id());
    let graph = Arc::new(DgraphGraphStore::new(client.clone()));
    let frontier = Arc::new(
        DgraphProjectionFrontier::open(client.clone(), &namespace)
            .await
            .expect("the frontier opens"),
    );
    let view = DgraphImpactView::new(client.clone(), graph.clone(), frontier.clone());
    let vulnerability = the_vulnerability(&tenant);

    // Seed the 521-artifact reference fixture through the projection frontier
    // (521 Contains + 1 AffectedBy = watermark 522).
    let seed_started = Instant::now();
    for index in 0..521 {
        frontier
            .apply_and_checkpoint(
                the_contains(&tenant, "evt-slo-load", index),
                &delivery_of(&stream, index as u64, "evt-slo-load"),
            )
            .await
            .expect("the fixture loads through the frontier");
    }
    let seed_ms = seed_started.elapsed().as_millis();
    let watermark = view.said_version(&tenant).await.expect("the watermark");
    assert_eq!(
        watermark, 522,
        "reference fixture watermark must be 522 (521 artifacts + 1 vulnerability)"
    );

    let limits = GraphReadLimits::probe();

    // Warmup before collecting samples so gRPC/Dgraph caches stabilize.
    const WARMUP_RUNS: usize = 3;
    for _ in 0..WARMUP_RUNS {
        let radius = blast_radius_dgraph(graph.as_ref(), &tenant, &vulnerability, &limits)
            .await
            .expect("warmup blast_radius_dgraph runs");
        assert_eq!(radius.affected_subjects.len(), 521);
        assert_eq!(radius.affected_components.len(), 1);
    }

    // 20 measured samples of the direct blast_radius_dgraph walk.
    const SAMPLES: usize = 20;
    const SLO_P95_MS: u64 = 50;
    let mut samples: Vec<Duration> = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let started = Instant::now();
        let radius = blast_radius_dgraph(graph.as_ref(), &tenant, &vulnerability, &limits)
            .await
            .expect("measured blast_radius_dgraph runs");
        samples.push(started.elapsed());
        assert_eq!(radius.affected_subjects.len(), 521);
        assert_eq!(radius.affected_components.len(), 1);
        assert_eq!(radius.depths.len(), 521);
        assert!(radius.depths.iter().all(|d| d.depth == 1));
        assert!(radius.affected_deployments.is_empty());
    }

    let mut sorted = samples.clone();
    sorted.sort();
    let min = sorted[0];
    let p50 = sorted[sorted.len() / 2];
    let p95 = nearest_rank_p95(&samples);
    let max = *sorted.last().expect("non-empty samples");
    let loadavg = std::fs::read_to_string("/proc/loadavg")
        .unwrap_or_default()
        .trim()
        .to_owned();

    let p95_ms = p95.as_secs_f64() * 1_000.0;
    let passed = p95 <= Duration::from_millis(SLO_P95_MS);

    eprintln!(
        "HSP318 AC2 SLO (521 artifacts, watermark={watermark}, seed={seed_ms}ms, warmup={WARMUP_RUNS}, samples={SAMPLES}): \
         min={:.2}ms p50={:.2}ms p95={:.2}ms max={:.2}ms threshold={SLO_P95_MS}ms passed={passed} loadavg=[{loadavg}]",
        min.as_secs_f64() * 1_000.0,
        p50.as_secs_f64() * 1_000.0,
        p95_ms,
        max.as_secs_f64() * 1_000.0,
    );

    // Emit incremental JSON report when requested by the UAT runner so
    // evidence persists even if the threshold assertion fails.
    if let Ok(report_path) = std::env::var("HODEI_SLO_REPORT_PATH") {
        let report = serde_json::json!({
            "test": "the_dgraph_blast_radius_meets_the_reference_p95_slo",
            "fixture_artifacts": 521,
            "watermark": watermark,
            "seed_ms": seed_ms,
            "warmup_runs": WARMUP_RUNS,
            "sample_count": SAMPLES,
            "threshold_ms": SLO_P95_MS,
            "min_ms": min.as_secs_f64() * 1_000.0,
            "p50_ms": p50.as_secs_f64() * 1_000.0,
            "p95_ms": p95_ms,
            "max_ms": max.as_secs_f64() * 1_000.0,
            "samples_us": samples.iter().map(|d| d.as_micros() as u64).collect::<Vec<_>>(),
            "loadavg": loadavg,
            "passed": passed,
        });
        if let Some(parent) = std::path::Path::new(&report_path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(
            &report_path,
            serde_json::to_string_pretty(&report).expect("serialize report"),
        )
        .expect("write SLO report");
    }

    assert!(
        passed,
        "blast_radius_dgraph p95 {:.2}ms exceeded the {SLO_P95_MS}ms SLO (min={:.2}ms p50={:.2}ms max={:.2}ms)",
        p95_ms,
        min.as_secs_f64() * 1_000.0,
        p50.as_secs_f64() * 1_000.0,
        max.as_secs_f64() * 1_000.0,
    );
}
