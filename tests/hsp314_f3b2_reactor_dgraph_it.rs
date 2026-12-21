//! HSP-314 F3b-2: the CVE reactor built over the Dgraph adapters.
//!
//! Gated on HODEI_GRAPH_IT_ENDPOINT like every Dgraph IT. The reactor is the
//! SAME `VulnerabilityReactor` the embedded profile runs, assembled by
//! `VulnerabilityReactor::over_dgraph`: no embedded engine is linked or
//! opened by this test. What it proves, against the real engine:
//!
//! - an accepted advisory opens the security case in the store of ITS
//!   account, materializes the impact view, turns the risk facts of the
//!   subject from "not measured" into measured, and takes back the
//!   concession the new truth refuses;
//! - the validity sweep reads the unrevoked concessions through the port:
//!   a lapsed one and one decided under a superseded policy are
//!   reevaluated and renewed, a healthy one is left alone, and a repeated
//!   pass says nothing twice;
//! - the reconciliation reads the deltas of every tenant through the port
//!   and brings the view up to the graph;
//! - the sink of the cases never lets an account write into another one;
//! - with the alpha unreachable every entry fails closed: an error, and
//!   nothing written.
//!
//! The outage is a local TCP relay between the client and the alpha that
//! the test cuts: no shared container is stopped.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use chrono::{Duration, Utc};
use hodei_artifacts_api::config::InvestigationConfig;
use hodei_artifacts_api::evidence_dgraph::DgraphEvidenceReader;
use hodei_artifacts_api::trust::hrn::artifact_hrn;
use hodei_artifacts_api::trust::promotion::TrustPlane;
use hodei_artifacts_api::trust::reaction::{
    DgraphReactorParts, PerTenantCaseSink, ReactorError, ReactorPorts, VulnerabilityReactor,
};
use hodei_catalog::{TrustGrant, TrustLedger};
use hodei_evidence::application::capsule::CapsuleAssembler;
use hodei_evidence::application::projection::{ProjectionDelivery, ProjectionFrontier};
use hodei_evidence::domain::delta::RelationDelta;
use hodei_evidence::domain::graph::{NodeKind, RelationType};
use hodei_evidence::ports::graph::{GraphReadLimits, GraphWriter};
use hodei_evidence::{ContentDigest, EvidenceId, GraphChangeSet, GraphNode, GraphRelation};
use hodei_evidence_storage::{DgraphEvidenceStore, DgraphGraphStore, DgraphProjectionFrontier};
use hodei_graph_client::schema::ensure_ready;
use hodei_graph_client::{GraphClient, GraphClientConfig, Tenant};
use hodei_reactive::reactions::{ImpactedSubject, SecurityCaseSink};
use hodei_risk::case::SecurityCase;
use hodei_risk::projection::vulnerability_hrn;
use hodei_risk_storage::dgraph_cases::DgraphSecurityCaseStore;
use hodei_risk_storage::dgraph_view::{DgraphBlastRadius, DgraphImpactView};
use hodei_risk_storage::impact_view::{ImpactMaterializer, ImpactSnapshot};
use hodei_risk_storage::subject_risk::{
    AdvisoryCatalog, AdvisorySeverity, DgraphRiskFacts, MemoryCatalog, RiskFactsReader,
};
use hodei_trust_policy::context::{Exposure, RiskFacts, TrustContext};
use hodei_trust_policy::{
    AuthorizationResult, DecisionId, DecisionStore, Outcome, PolicyRegistry, PromotionOutcome,
    PromotionRequest, Requirement, RequirementKind, TrustPolicy,
};
use hodei_trust_policy_storage::{DgraphDecisionStore, DgraphIntentStore, DgraphTrustStore};
use kernel::Hrn;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

#[path = "support/graph_profile.rs"]
mod graph_profile;

const REGION: &str = "eu";
const POLICY_ID: &str = "default";
const POLICY_VERSION: &str = "1.0.0";

/// The CycloneDX inventory of the artifact: `web` holds `lib-a`, which
/// depends on `lib-b` and `lib-c`. The advisory matches `lib-a` by purl and
/// the radius climbs from there to the artifact.
const INVENTORY: &str = r#"{
  "bomFormat": "CycloneDX",
  "specVersion": "1.7",
  "version": 1,
  "metadata": {
    "timestamp": "2026-03-04T10:15:00Z",
    "component": {
      "bom-ref": "pkg:oci/web@sha256:ac9da485d6eac8c161117ecd4155cf50bdb330c8241234d669aef1edba265a06",
      "type": "container",
      "name": "web",
      "version": "1.0.0",
      "purl": "pkg:oci/web@sha256:ac9da485d6eac8c161117ecd4155cf50bdb330c8241234d669aef1edba265a06"
    }
  },
  "components": [
    { "bom-ref": "pkg:maven/org.example/lib-a@1.2.3", "type": "library", "name": "lib-a", "version": "1.2.3", "purl": "pkg:maven/org.example/lib-a@1.2.3" },
    { "bom-ref": "pkg:maven/org.example/lib-b@2.0.0", "type": "library", "name": "lib-b", "version": "2.0.0", "purl": "pkg:maven/org.example/lib-b@2.0.0" },
    { "bom-ref": "pkg:golang/github.com/example/lib-c@v1.4.2", "type": "library", "name": "lib-c", "version": "v1.4.2", "purl": "pkg:golang/github.com/example/lib-c@v1.4.2" }
  ],
  "dependencies": [
    { "ref": "pkg:oci/web@sha256:ac9da485d6eac8c161117ecd4155cf50bdb330c8241234d669aef1edba265a06", "dependsOn": ["pkg:maven/org.example/lib-a@1.2.3"] },
    { "ref": "pkg:maven/org.example/lib-a@1.2.3", "dependsOn": ["pkg:maven/org.example/lib-b@2.0.0"] },
    { "ref": "pkg:maven/org.example/lib-b@2.0.0", "dependsOn": ["pkg:golang/github.com/example/lib-c@v1.4.2"] },
    { "ref": "pkg:golang/github.com/example/lib-c@v1.4.2", "dependsOn": [] }
  ]
}"#;

fn osv(id: &str) -> String {
    serde_json::json!({
        "schema_version": "1.6.0",
        "id": id,
        "modified": "2026-11-18T00:00:00Z",
        "affected": [
            { "package": { "ecosystem": "Maven", "name": "lib-a", "purl": "pkg:maven/org.example/lib-a@1.2.3" } }
        ]
    })
    .to_string()
}

fn config_for(endpoint: &str) -> GraphClientConfig {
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
    GraphClientConfig::from_toml_str(&text).expect("the IT configuration validates")
}

async fn connect_to(endpoint: &str) -> Arc<GraphClient> {
    let mut client = GraphClient::connect(config_for(endpoint))
        .await
        .expect("Dgraph connects");
    client.login().await.expect("Dgraph ACL login succeeds");
    ensure_ready(&client)
        .await
        .expect("the versioned schema boots");
    Arc::new(client)
}

fn endpoint() -> Option<String> {
    let endpoint = std::env::var("HODEI_GRAPH_IT_ENDPOINT").ok();
    if endpoint.is_none() {
        eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set");
    }
    endpoint
}

fn nonce() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos()
        .to_string()
}

/// A relay to the alpha that the test can cut: cutting it drops every open
/// connection and stops listening, so the client's next call fails for real.
struct Relay {
    endpoint: String,
    tasks: JoinSet<()>,
}

impl Relay {
    async fn to(target: String) -> Relay {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("relay binds");
        let endpoint = listener.local_addr().expect("relay address").to_string();
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                let Ok((mut inbound, _)) = listener.accept().await else {
                    return;
                };
                let target = target.clone();
                connections.spawn(async move {
                    if let Ok(mut outbound) = TcpStream::connect(target).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                });
            }
        });
        Relay { endpoint, tasks }
    }

    fn cut(&mut self) {
        self.tasks.abort_all();
    }
}

/// The reactor over the Dgraph adapters, with the readers a test asserts
/// through. Every account is unique to the stack, so the shared alpha never
/// mixes two tests.
struct Stack {
    client: Arc<GraphClient>,
    account: String,
    tenant: Hrn,
    advisory_id: String,
    advisory: Hrn,
    trust: Arc<DgraphTrustStore>,
    decisions: Arc<DgraphDecisionStore>,
    plane: Arc<TrustPlane>,
    reactor: VulnerabilityReactor,
    view: Arc<DgraphImpactView>,
    facts: DgraphRiskFacts,
    frontier: Arc<DgraphProjectionFrontier>,
}

async fn stack(client: Arc<GraphClient>, tag: &str) -> Stack {
    stack_with(client, tag, None).await
}

/// `lifecycle` makes the plane the production per-account one (HSP-321);
/// without it the plane decides with the process-wide registry.
async fn stack_with(
    client: Arc<GraphClient>,
    tag: &str,
    lifecycle: Option<Arc<dyn hodei_trust_policy::LifecycleStore>>,
) -> Stack {
    let suffix = nonce();
    let account = format!("{tag}{}", &suffix[suffix.len() - 12..]);
    let namespace = format!("f3b2-{account}");
    let limits = InvestigationConfig::default();
    let tenant = Hrn::from_string(&format!(
        "hrn:hodei:artifacts:{REGION}:{account}:artifact/{account}"
    ))
    .expect("a tenant HRN");
    let advisory_id = format!("GHSA-f3b2-{account}");
    let advisory = vulnerability_hrn(&tenant, &advisory_id);

    let trust = Arc::new(
        DgraphTrustStore::open(
            client.clone(),
            Tenant::new(&namespace).expect("the namespace validates"),
        )
        .await
        .expect("the trust store opens"),
    );
    let decisions = Arc::new(
        DgraphDecisionStore::open(client.clone())
            .await
            .expect("the decision store opens"),
    );
    let registry = PolicyRegistry::empty();
    registry.activate(
        TrustPolicy::new(
            POLICY_ID,
            POLICY_VERSION,
            vec![Requirement::denying(
                RequirementKind::NoReachableCriticalVulnerability,
            )],
        ),
        "it",
        "the policy of the reactor IT",
        Utc::now(),
    );
    let plane = Arc::new(match lifecycle {
        Some(lifecycle) => TrustPlane::per_account(
            decisions.clone() as Arc<dyn DecisionStore>,
            lifecycle,
            PolicyRegistry::empty(),
            POLICY_ID,
            Duration::hours(1),
        ),
        None => TrustPlane::new(
            decisions.clone() as Arc<dyn DecisionStore>,
            registry,
            POLICY_ID,
            Duration::hours(1),
        ),
    });

    let graph = Arc::new(DgraphGraphStore::new(client.clone()));
    let frontier = Arc::new(
        DgraphProjectionFrontier::open(client.clone(), &namespace)
            .await
            .expect("the frontier opens"),
    );
    let view = Arc::new(DgraphImpactView::new(
        client.clone(),
        graph,
        frontier.clone(),
    ));
    let catalog: Arc<dyn AdvisoryCatalog> = Arc::new(MemoryCatalog::new([(
        advisory.to_string(),
        AdvisorySeverity::Critical,
    )]));
    let facts_reader: Arc<dyn RiskFactsReader> =
        Arc::new(DgraphRiskFacts::new(view.clone(), catalog.clone()));
    let evidence = Arc::new(DgraphEvidenceReader::new(Arc::new(
        DgraphEvidenceStore::open(client.clone())
            .await
            .expect("the evidence store opens"),
    )));
    let reactor = VulnerabilityReactor::over_dgraph(DgraphReactorParts {
        client: client.clone(),
        namespace,
        trust: trust.clone(),
        decisions: decisions.clone(),
        plane: plane.clone(),
        evidence,
        risk_facts: facts_reader,
        limits,
    })
    .await
    .expect("the reactor opens over the graph authority");

    Stack {
        client,
        account,
        tenant,
        advisory_id,
        advisory,
        trust,
        decisions,
        plane,
        reactor,
        facts: DgraphRiskFacts::new(view.clone(), catalog),
        view,
        frontier,
    }
}

/// The subject, digest and grant of a promotion the way the promotion
/// endpoint leaves them: a decision that advanced, and the concession it
/// wrote in the book.
struct Promoted {
    subject: Hrn,
    digest: ContentDigest,
    repository: String,
    grant: TrustGrant,
}

/// Promotes a fresh artifact and writes its concession. `lapsed` makes the
/// horizon end an hour ago; `policy_version` is the version stamped on the
/// concession (the one the plane decides with when `None`).
async fn promote(
    stack: &Stack,
    repository: &str,
    lapsed: bool,
    policy_version: Option<&str>,
) -> Promoted {
    promote_in(stack, &stack.account, repository, lapsed, policy_version).await
}

async fn promote_in(
    stack: &Stack,
    account: &str,
    repository: &str,
    lapsed: bool,
    policy_version: Option<&str>,
) -> Promoted {
    let digest = ContentDigest::of_bytes(format!("f3b2-{}-{repository}", account).as_bytes());
    let subject = artifact_hrn(REGION, account, repository, &digest);
    let now = Utc::now();
    let capsule = CapsuleAssembler::new().assemble(&subject, &[], now);
    let context = TrustContext::builder(&capsule)
        .with_digest(format!("sha256:{}", digest.value))
        .with_risk(RiskFacts {
            critical_known: 0,
            critical_reachable: 0,
            exposure: Exposure::Internal,
            vex_accepted: 0,
            established: true,
            risk_version: 0,
            contextual: None,
        })
        .assembled_at(now)
        .build();
    let id = DecisionId::new(format!("dec-seed-{}-{repository}", account));
    let outcome = stack
        .plane
        .service()
        .request_promotion(
            id.clone(),
            PromotionRequest::new(
                format!("corr-{}-{repository}", account),
                "seed",
                account.to_string(),
                subject.to_string(),
                "trusted",
                now,
            ),
            AuthorizationResult::Permit,
            context,
            POLICY_ID,
        )
        .await
        .expect("the promotion is decided");
    assert!(
        matches!(outcome, PromotionOutcome::Promoted),
        "the seed promotion must advance: {outcome:?}"
    );
    let decision = stack
        .decisions
        .get(&id)
        .await
        .expect("the decision store answers")
        .expect("the decision was written");
    let grant = TrustGrant {
        account: account.to_string(),
        repository: repository.to_string(),
        digest: digest.clone(),
        decision_id: id.as_str().to_string(),
        actor: "seed".to_string(),
        granted_at: now,
        revoked_at: None,
        revoked_by: None,
        revoke_reason: None,
        subject: Some(subject.to_string()),
        policy_version: Some(
            policy_version
                .map(str::to_string)
                .unwrap_or_else(|| decision.trust.policy_version.clone()),
        ),
        capsule_hash: decision.trust.capsule_hash.clone(),
        risk_version: Some(decision.trust.risk_version),
        valid_until: Some(if lapsed {
            now - Duration::hours(1)
        } else {
            stack.plane.validity_of(&decision, now)
        }),
    };
    stack
        .trust
        .grant(std::slice::from_ref(&grant))
        .await
        .expect("the concession is written");
    Promoted {
        subject,
        digest,
        repository: repository.to_string(),
        grant,
    }
}

async fn active(stack: &Stack, promoted: &Promoted) -> Option<TrustGrant> {
    stack
        .trust
        .active_grant(
            &stack.account,
            &promoted.repository,
            &promoted.digest,
            Utc::now(),
        )
        .await
        .expect("the book answers")
}

fn a_node(tenant: &Hrn, kind: NodeKind, label: &str, name: &str) -> GraphNode {
    GraphNode::new(
        Hrn::from_string(&format!(
            "hrn:hodei:artifacts:{REGION}:{}:{label}/{name}",
            tenant.account_id()
        ))
        .expect("a node HRN"),
        tenant.clone(),
        kind,
        Utc::now(),
    )
}

fn hrn_of(tenant: &Hrn, label: &str, name: &str) -> Hrn {
    Hrn::from_string(&format!(
        "hrn:hodei:artifacts:{REGION}:{}:{label}/{name}",
        tenant.account_id()
    ))
    .expect("an HRN")
}

/// An artifact that holds the vulnerable component, with its cause.
fn the_contains(stack: &Stack, cause: &str, index: usize) -> GraphChangeSet {
    let tenant = &stack.tenant;
    let evidence = EvidenceId::new(format!("ev-{index}"));
    let shared = EvidenceId::new("ev-shared");
    GraphChangeSet::empty()
        .with_cause(cause)
        .with_node(a_node(
            tenant,
            NodeKind::Component,
            "Component",
            "lib-shared",
        ))
        .with_node(GraphNode::new(
            stack.advisory.clone(),
            tenant.clone(),
            NodeKind::Vulnerability,
            Utc::now(),
        ))
        .with_node(a_node(
            tenant,
            NodeKind::Artifact,
            "Artifact",
            &format!("app-{index}"),
        ))
        .with_node(a_node(
            tenant,
            NodeKind::Evidence,
            "evidence",
            &format!("ev-{index}"),
        ))
        .with_node(a_node(tenant, NodeKind::Evidence, "evidence", "ev-shared"))
        .with_relation(GraphRelation::new(
            RelationType::Contains,
            hrn_of(tenant, "Artifact", &format!("app-{index}")),
            hrn_of(tenant, "Component", "lib-shared"),
            tenant.clone(),
            evidence,
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::AffectedBy,
            hrn_of(tenant, "Component", "lib-shared"),
            stack.advisory.clone(),
            tenant.clone(),
            shared,
            Utc::now(),
        ))
}

fn delivery_of(stack: &Stack, position: u64, event: &str) -> ProjectionDelivery {
    ProjectionDelivery {
        consumer: "graph-projector".to_owned(),
        stream_id: format!("tenant-{}", stack.account),
        position,
        event_id: event.to_owned(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_accepted_advisory_opens_the_case_measures_the_facts_and_takes_back_the_grant() {
    let Some(endpoint) = endpoint() else {
        return;
    };
    let stack = stack(connect_to(&endpoint).await, "acc").await;
    // The admission carries an inventory document, so the durable
    // evidence writer must be wired: an inventory that is admitted is
    // persisted, not only projected.
    let records = Arc::new(
        DgraphEvidenceStore::open(stack.client.clone())
            .await
            .unwrap(),
    );
    let blobs_dir = tempfile::tempdir().unwrap();
    let blobs = Arc::new(hodei_hub::blob::FileBlobStore::new(blobs_dir.path()).unwrap());
    let stack = Stack {
        reactor: stack.reactor.with_inventory_writer(records, blobs),
        ..stack
    };
    let promoted = promote(&stack, "releases", false, None).await;
    assert!(
        active(&stack, &promoted).await.is_some(),
        "the seed concession serves before the advisory"
    );
    // Nothing was measured yet: the view has no route for the account.
    let before = stack
        .facts
        .risk_facts(&stack.tenant, &promoted.subject)
        .await
        .expect("the facts answer");
    assert!(
        !before.established && before.critical_reachable == 0,
        "before the advisory the facts are not measured: {before:?}"
    );

    let admission = stack
        .reactor
        .admit_advisory(
            &stack.account,
            REGION,
            "releases",
            &promoted.digest,
            &osv(&stack.advisory_id),
            Some(INVENTORY),
        )
        .await
        .expect("the advisory is admitted over the graph authority");
    assert_eq!(admission.advisory, stack.advisory.to_string());
    assert!(!admission.duplicate);
    assert!(admission.receipts > 0, "the cycle closed receipts");
    assert!(admission.cut.is_none(), "the chain was not cut");

    // The case is in the store of ITS account.
    let case = DgraphSecurityCaseStore::new(stack.client.clone(), stack.tenant.clone())
        .get(&SecurityCase::id_for(&stack.advisory.to_string()))
        .await
        .expect("the case store answers")
        .expect("the case was opened");
    assert!(
        case.blast_radius
            .affected_subjects
            .contains(&promoted.subject.to_string()),
        "the case names the impacted subject: {case:?}"
    );

    // The impact view was materialized and the facts are now MEASURED.
    let rows = stack
        .view
        .rows_reaching(&stack.tenant, &promoted.subject)
        .await
        .expect("the view answers");
    assert_eq!(rows.len(), 1, "one advisory reaches the subject: {rows:?}");
    assert_eq!(rows[0].advisory, stack.advisory.to_string());
    let after = stack
        .facts
        .risk_facts(&stack.tenant, &promoted.subject)
        .await
        .expect("the facts answer");
    assert!(after.established, "the facts are measured: {after:?}");
    assert_eq!(after.critical_reachable, 1);

    // The new truth refuses the subject: the concession is taken back.
    assert!(
        active(&stack, &promoted).await.is_none(),
        "the reevaluation revoked the concession the CVE touches"
    );

    // The same advisory is the same event: said once.
    let again = stack
        .reactor
        .admit_advisory(
            &stack.account,
            REGION,
            "releases",
            &promoted.digest,
            &osv(&stack.advisory_id),
            Some(INVENTORY),
        )
        .await
        .expect("the redelivery is answered");
    assert!(again.duplicate, "a redelivery is not a new event");
}

#[tokio::test(flavor = "multi_thread")]
async fn reactor_admission_preserves_inventory_and_scoped_coverage() {
    use hodei_evidence::domain::capsule::{DimensionName, DimensionState};
    use hodei_evidence::domain::evidence::{
        EvidenceRecord, EvidenceType, EvidenceVerification, Normalization,
    };
    use hodei_evidence::ports::EvidenceStore;
    use hodei_hub::BlobStore;
    let Some(endpoint) = endpoint() else {
        return;
    };
    let mut stack = stack(connect_to(&endpoint).await, "sbom").await;
    let promoted = promote(&stack, "releases", false, None).await;
    let records = Arc::new(
        DgraphEvidenceStore::open(stack.client.clone())
            .await
            .unwrap(),
    );
    let dir = tempfile::tempdir().unwrap();
    let blobs = Arc::new(hodei_hub::blob::FileBlobStore::new(dir.path()).unwrap());
    let mut json: serde_json::Value = serde_json::from_str(INVENTORY).unwrap();
    let root = json["metadata"]["component"]["bom-ref"]
        .as_str()
        .unwrap()
        .to_string();
    json["compositions"] = serde_json::json!([{"aggregate":"incomplete","assemblies":[root]}]);
    let document = json.to_string();
    let raw_digest = ContentDigest::of_bytes(document.as_bytes());
    let legacy = EvidenceRecord::builder(
        EvidenceId::new(format!("legacy-{}", stack.account)),
        stack.tenant.clone(),
    )
    .subjects(vec![promoted.subject.clone()])
    .evidence_type(EvidenceType::Sbom)
    .content(hodei_evidence::ContentRef::by_digest(raw_digest.clone()))
    .verification(EvidenceVerification::verified("signature"))
    .normalization(Normalization::new("cyclonedx", "1.0.0"))
    .build();
    records.put(legacy.clone()).await.unwrap();
    stack.reactor = stack
        .reactor
        .with_inventory_writer(records.clone(), blobs.clone());
    for _ in 0..2 {
        stack
            .reactor
            .admit_advisory(
                &stack.account,
                REGION,
                "releases",
                &promoted.digest,
                &osv(&stack.advisory_id),
                Some(&document),
            )
            .await
            .expect("admission succeeds");
    }
    assert_eq!(blobs.get(&raw_digest).await.unwrap(), document.as_bytes());
    let found = records
        .evidence_of_subject(&stack.account, &promoted.subject)
        .await
        .unwrap();
    assert_eq!(
        found.len(),
        2,
        "retry adds no duplicate and preserves historical evidence"
    );
    assert_eq!(records.get(legacy.id()).await.unwrap(), Some(legacy));
    let new = found
        .iter()
        .find(|r| r.normalization().version == "2.0.0")
        .unwrap();
    assert_eq!(new.verification(), &EvidenceVerification::unverified());
    let capsule = CapsuleAssembler::new().assemble(&promoted.subject, &found, Utc::now());
    assert_eq!(
        capsule
            .profile
            .dimension(&DimensionName::InventoryCompleteness)
            .unwrap()
            .state,
        DimensionState::Partial
    );
    assert!(
        records
            .evidence_of_subject("another-account", &promoted.subject)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn graph_failure_does_not_publish_inventory_evidence() {
    use hodei_evidence::ports::EvidenceStore;
    use hodei_hub::BlobStore;
    let Some(endpoint) = endpoint() else {
        return;
    };
    let mut relay = Relay::to(endpoint.clone()).await;
    let mut stack = stack(connect_to(&relay.endpoint).await, "sbomfail").await;
    let direct = connect_to(&endpoint).await;
    let records = Arc::new(DgraphEvidenceStore::open(direct).await.unwrap());
    let dir = tempfile::tempdir().unwrap();
    let blobs = Arc::new(hodei_hub::blob::FileBlobStore::new(dir.path()).unwrap());
    stack.reactor = stack
        .reactor
        .with_inventory_writer(records.clone(), blobs.clone());
    let digest = ContentDigest::of_bytes(b"graph-failure-artifact");
    let subject = artifact_hrn(REGION, &stack.account, "releases", &digest);
    let inventory_digest = ContentDigest::of_bytes(INVENTORY.as_bytes());
    relay.cut();
    let failure = stack
        .reactor
        .admit_advisory(
            &stack.account,
            REGION,
            "releases",
            &digest,
            &osv(&stack.advisory_id),
            Some(INVENTORY),
        )
        .await;
    assert!(matches!(failure, Err(ReactorError::Unavailable(_))));
    assert!(
        records
            .evidence_of_subject(&stack.account, &subject)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        blobs.get(&inventory_digest).await,
        Err(hodei_hub::blob::BlobError::NotFound)
    ));
}

struct FailFirstEvidenceWrite {
    inner: Arc<DgraphEvidenceStore>,
    first: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl hodei_evidence::ports::EvidenceStore for FailFirstEvidenceWrite {
    async fn put(
        &self,
        evidence: hodei_evidence::EvidenceRecord,
    ) -> Result<EvidenceId, hodei_evidence::StoreError> {
        if self.first.swap(false, Ordering::SeqCst) {
            return Err(hodei_evidence::StoreError::Unavailable(
                "injected write failure".into(),
            ));
        }
        self.inner.put(evidence).await
    }
    async fn get(
        &self,
        id: &EvidenceId,
    ) -> Result<Option<hodei_evidence::EvidenceRecord>, hodei_evidence::StoreError> {
        self.inner.get(id).await
    }
    async fn find_by_external_id(
        &self,
        producer: &hodei_evidence::Producer,
        external_id: &str,
    ) -> Result<Option<hodei_evidence::EvidenceRecord>, hodei_evidence::StoreError> {
        self.inner.find_by_external_id(producer, external_id).await
    }
    async fn evidence_of_subject(
        &self,
        account: &str,
        subject: &Hrn,
    ) -> Result<Vec<hodei_evidence::EvidenceRecord>, hodei_evidence::StoreError> {
        self.inner.evidence_of_subject(account, subject).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn writer_failure_after_graph_write_is_recovered_by_retry() {
    use hodei_evidence::ports::EvidenceStore;
    use hodei_hub::BlobStore;
    let Some(endpoint) = endpoint() else {
        return;
    };
    let mut stack = stack(connect_to(&endpoint).await, "sbomretry").await;
    let promoted = promote(&stack, "releases", false, None).await;
    assert!(
        active(&stack, &promoted).await.is_some(),
        "the grant serves before the failure"
    );
    let records = Arc::new(
        DgraphEvidenceStore::open(stack.client.clone())
            .await
            .unwrap(),
    );
    let failing = Arc::new(FailFirstEvidenceWrite {
        inner: records.clone(),
        first: std::sync::atomic::AtomicBool::new(true),
    });
    let dir = tempfile::tempdir().unwrap();
    let blobs = Arc::new(hodei_hub::blob::FileBlobStore::new(dir.path()).unwrap());
    stack.reactor = stack.reactor.with_inventory_writer(failing, blobs.clone());
    let advisory = osv(&stack.advisory_id);
    let first = stack
        .reactor
        .admit_advisory(
            &stack.account,
            REGION,
            "releases",
            &promoted.digest,
            &advisory,
            Some(INVENTORY),
        )
        .await;
    assert!(matches!(first, Err(ReactorError::Unavailable(_))));
    assert!(
        records
            .evidence_of_subject(&stack.account, &promoted.subject)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        blobs
            .get(&ContentDigest::of_bytes(INVENTORY.as_bytes()))
            .await
            .unwrap(),
        INVENTORY.as_bytes()
    );
    assert!(
        active(&stack, &promoted).await.is_none(),
        "the vulnerable grant is revoked before the writer retry"
    );
    let grants = stack
        .trust
        .grants_of(&stack.account, "releases")
        .await
        .unwrap();
    let revoked = grants
        .iter()
        .find(|grant| grant.decision_id == promoted.grant.decision_id)
        .unwrap();
    assert!(revoked.revoke_reason.is_some());
    assert!(
        !stack
            .view
            .rows_reaching(&stack.tenant, &promoted.subject)
            .await
            .unwrap()
            .is_empty(),
        "the graph was written before the writer failed"
    );
    for _ in 0..2 {
        stack
            .reactor
            .admit_advisory(
                &stack.account,
                REGION,
                "releases",
                &promoted.digest,
                &advisory,
                Some(INVENTORY),
            )
            .await
            .expect("retry converges");
    }
    assert_eq!(
        records
            .evidence_of_subject(&stack.account, &promoted.subject)
            .await
            .unwrap()
            .len(),
        1
    );
}

struct PausedEvidenceWrite {
    inner: Arc<DgraphEvidenceStore>,
    first: std::sync::atomic::AtomicBool,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
#[async_trait]
impl hodei_evidence::ports::EvidenceStore for PausedEvidenceWrite {
    async fn put(
        &self,
        evidence: hodei_evidence::EvidenceRecord,
    ) -> Result<EvidenceId, hodei_evidence::StoreError> {
        if self.first.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.inner.put(evidence).await
    }
    async fn get(
        &self,
        id: &EvidenceId,
    ) -> Result<Option<hodei_evidence::EvidenceRecord>, hodei_evidence::StoreError> {
        self.inner.get(id).await
    }
    async fn find_by_external_id(
        &self,
        producer: &hodei_evidence::Producer,
        external_id: &str,
    ) -> Result<Option<hodei_evidence::EvidenceRecord>, hodei_evidence::StoreError> {
        self.inner.find_by_external_id(producer, external_id).await
    }
    async fn evidence_of_subject(
        &self,
        account: &str,
        subject: &Hrn,
    ) -> Result<Vec<hodei_evidence::EvidenceRecord>, hodei_evidence::StoreError> {
        self.inner.evidence_of_subject(account, subject).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelled_blocked_inventory_writer_cannot_delay_security_reaction() {
    use hodei_evidence::domain::capsule::{DimensionName, DimensionState};
    use hodei_evidence::ports::EvidenceStore;
    let Some(endpoint) = endpoint() else {
        return;
    };
    let mut stack = stack(connect_to(&endpoint).await, "sbomblocked").await;
    let target = promote(&stack, "releases", false, None).await;
    assert!(active(&stack, &target).await.is_some());
    let records = Arc::new(
        DgraphEvidenceStore::open(stack.client.clone())
            .await
            .unwrap(),
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let blocked = Arc::new(PausedEvidenceWrite {
        inner: records.clone(),
        first: std::sync::atomic::AtomicBool::new(true),
        entered: entered.clone(),
        release: Arc::new(tokio::sync::Notify::new()),
    });
    let dir = tempfile::tempdir().unwrap();
    let blobs = Arc::new(hodei_hub::blob::FileBlobStore::new(dir.path()).unwrap());
    stack.reactor = stack.reactor.with_inventory_writer(blocked, blobs);
    let advisory = osv(&stack.advisory_id);
    {
        let pending = stack.reactor.admit_advisory(
            &stack.account,
            REGION,
            "releases",
            &target.digest,
            &advisory,
            Some(INVENTORY),
        );
        tokio::pin!(pending);
        tokio::select! {
            _ = entered.notified() => {},
            result = &mut pending => panic!("writer did not block: {result:?}"),
            _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => panic!("writer was not reached"),
        }
        assert!(
            records
                .evidence_of_subject(&stack.account, &target.subject)
                .await
                .unwrap()
                .is_empty()
        );
        let capsule = CapsuleAssembler::new().assemble(&target.subject, &[], Utc::now());
        assert_eq!(
            capsule
                .profile
                .dimension(&DimensionName::InventoryCompleteness)
                .unwrap()
                .state,
            DimensionState::Missing
        );
        assert!(
            active(&stack, &target).await.is_none(),
            "the critical-risk policy revoked before the writer was released"
        );
        let history = stack
            .decisions
            .list_for_subject(&stack.account, &target.subject.to_string())
            .await
            .unwrap();
        assert!(
            history.iter().any(|d| d.outcome == Outcome::Deny),
            "the reaction issued a conservative denial with no new inventory metadata"
        );
    }
    assert!(
        records
            .evidence_of_subject(&stack.account, &target.subject)
            .await
            .unwrap()
            .is_empty()
    );
    for _ in 0..2 {
        stack
            .reactor
            .admit_advisory(
                &stack.account,
                REGION,
                "releases",
                &target.digest,
                &advisory,
                Some(INVENTORY),
            )
            .await
            .expect("retry converges");
    }
    assert_eq!(
        records
            .evidence_of_subject(&stack.account, &target.subject)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(active(&stack, &target).await.is_none());
}

struct FailedRebuild;
#[async_trait]
impl ImpactMaterializer for FailedRebuild {
    async fn rebuild_advisory(&self, _: &Hrn, _: &Hrn) -> Result<ImpactSnapshot, String> {
        Err("injected rebuild failure".into())
    }
    async fn invalidated_by(&self, _: &RelationDelta) -> Result<Vec<Hrn>, String> {
        Err("injected rebuild failure".into())
    }
    async fn apply_delta(&self, _: &RelationDelta) -> Result<Vec<Hrn>, String> {
        Err("injected rebuild failure".into())
    }
}

struct FailedOutbox(Arc<AtomicUsize>);
#[async_trait]
impl hodei_reactive::intent::IntentOutbox for FailedOutbox {
    async fn status(
        &self,
        _: &str,
    ) -> Result<Option<hodei_reactive::intent::IntentStatus>, String> {
        Err("injected outbox failure".into())
    }
    async fn put_pending(&self, _: &hodei_reactive::intent::Intent) -> Result<(), String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err("injected outbox failure".into())
    }
    async fn claim(
        &self,
        _: &str,
        _: &str,
        _: chrono::DateTime<Utc>,
        _: chrono::DateTime<Utc>,
    ) -> Result<Option<hodei_reactive::intent::Intent>, String> {
        Err("injected outbox failure".into())
    }
    async fn record_receipt(
        &self,
        _: &str,
        _: &hodei_reactive::intent::Receipt,
    ) -> Result<(), String> {
        Err("injected outbox failure".into())
    }
    async fn recover_pending(
        &self,
        _: chrono::DateTime<Utc>,
    ) -> Result<Vec<hodei_reactive::intent::Intent>, String> {
        Err("injected outbox failure".into())
    }
    async fn reconcile(&self, _: &str) -> Result<(), String> {
        Err("injected outbox failure".into())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_rebuild_or_dispatch_never_reaches_inventory_writer() {
    let Some(endpoint) = endpoint() else {
        return;
    };
    for fail_rebuild in [true, false] {
        let stack = stack(
            connect_to(&endpoint).await,
            if fail_rebuild { "sfview" } else { "sfdispatch" },
        )
        .await;
        let target = promote(&stack, "releases", false, None).await;
        let other = promote(&stack, "other", false, None).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let view: Arc<dyn ImpactMaterializer> = if fail_rebuild {
            Arc::new(FailedRebuild)
        } else {
            stack.view.clone()
        };
        let catalog: Arc<dyn AdvisoryCatalog> = Arc::new(MemoryCatalog::new([(
            stack.advisory.to_string(),
            AdvisorySeverity::Critical,
        )]));
        let facts: Arc<dyn RiskFactsReader> =
            Arc::new(DgraphRiskFacts::new(stack.view.clone(), catalog));
        let mut ports = reactor_ports(&stack, view, facts).await;
        if !fail_rebuild {
            ports.outbox = Arc::new(FailedOutbox(calls.clone()));
        }
        let records = Arc::new(
            DgraphEvidenceStore::open(stack.client.clone())
                .await
                .unwrap(),
        );
        let failing = Arc::new(FailFirstEvidenceWrite {
            inner: records,
            first: std::sync::atomic::AtomicBool::new(true),
        });
        let dir = tempfile::tempdir().unwrap();
        let blobs = Arc::new(hodei_hub::blob::FileBlobStore::new(dir.path()).unwrap());
        let reactor =
            VulnerabilityReactor::from_ports(ports).with_inventory_writer(failing.clone(), blobs);
        assert!(active(&stack, &target).await.is_some());
        assert!(active(&stack, &other).await.is_some());
        let result = reactor
            .admit_advisory(
                &stack.account,
                REGION,
                "releases",
                &target.digest,
                &osv(&stack.advisory_id),
                Some(INVENTORY),
            )
            .await;
        assert!(matches!(result, Err(ReactorError::Unavailable(_))));
        assert!(
            failing.first.load(Ordering::SeqCst),
            "writer was not reached"
        );
        assert!(
            active(&stack, &other).await.is_some(),
            "another repository and digest remain untouched"
        );
        if !fail_rebuild {
            assert!(
                calls.load(Ordering::SeqCst) > 0,
                "dispatch actually reached the failed outbox"
            );
        }
    }
}

struct PendingProbePlanner;
#[async_trait]
impl hodei_reactive::intent::PlanningBehavior for PendingProbePlanner {
    fn name(&self) -> &str {
        "pending_probe"
    }
    fn subscription(&self) -> hodei_reactive::events::Subscription {
        hodei_reactive::events::Subscription::to(
            hodei_reactive::events::EventKind::VulnerabilityAccepted,
        )
    }
    fn guard(&self, _: &hodei_reactive::events::Event) -> hodei_reactive::behavior::GuardOutcome {
        hodei_reactive::behavior::GuardOutcome::Pass
    }
    async fn plan(
        &self,
        event: &hodei_reactive::events::Event,
        scope: &hodei_reactive::intent::ReadScope,
    ) -> Result<hodei_reactive::intent::Plan, hodei_reactive::behavior::BehaviorError> {
        let origin =
            hodei_reactive::intent::IntentOrigin::of(self.name(), event, &scope.origin.causation);
        let intent = hodei_reactive::intent::Intent::new(
            origin,
            &scope.tenant,
            "probe",
            "one",
            "one",
            serde_json::json!({}),
        );
        Ok(hodei_reactive::intent::Plan {
            intents: vec![intent],
            events: vec![],
        })
    }
}
struct PendingProbeExecutor(AtomicUsize);
#[async_trait]
impl hodei_reactive::intent::IntentExecutor for PendingProbeExecutor {
    async fn apply(&self, _: &hodei_reactive::intent::Intent) -> hodei_reactive::intent::Receipt {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            hodei_reactive::intent::Receipt::Failed {
                reason: "injected transient failure".into(),
                retryable: true,
            }
        } else {
            hodei_reactive::intent::Receipt::Applied
        }
    }
}

#[tokio::test]
async fn duplicate_delivery_finishes_the_recorded_pending_intent() {
    use hodei_reactive::events::{Event, EventKind};
    use hodei_reactive::execution::{Budget, ExecutionOutcome};
    use hodei_reactive::intent::InMemoryIntentOutbox;
    use hodei_reactive::runtime::{InMemoryExecutionStore, ReactiveRuntime};
    let outbox = Arc::new(InMemoryIntentOutbox::empty());
    let executor = Arc::new(PendingProbeExecutor(AtomicUsize::new(0)));
    let mut runtime =
        ReactiveRuntime::new(Arc::new(InMemoryExecutionStore::empty()), Budget::default())
            .with_tenant("acme");
    runtime.with_outbox(outbox.clone());
    runtime.register_planned(Arc::new(PendingProbePlanner), executor.clone());
    let at = Utc::now();
    let event = Event::new(
        "pending-probe",
        EventKind::VulnerabilityAccepted,
        serde_json::json!({}),
        at,
    );
    let first = runtime.dispatch_planned(event.clone(), at).await.unwrap();
    assert!(
        first
            .executions
            .iter()
            .any(|e| matches!(e.outcome, ExecutionOutcome::Failed { .. }))
    );
    let identity = "intent:pending_probe:pending-probe:one";
    assert_eq!(outbox.state_of(identity).as_deref(), Some("pending"));
    let second = runtime.dispatch_planned(event, at).await.unwrap();
    assert!(!second.duplicates.is_empty());
    assert!(second.executions.iter().all(|e| !matches!(
        e.outcome,
        ExecutionOutcome::Failed { .. }
            | ExecutionOutcome::Unknown { .. }
            | ExecutionOutcome::Cut { .. }
    )));
    assert!(second.incomplete.is_empty());
    assert_eq!(second.applied.len(), 1);
    assert_eq!(outbox.state_of(identity).as_deref(), Some("applied"));
    assert_eq!(executor.0.load(Ordering::SeqCst), 2);
    assert_eq!(
        runtime
            .resume(at + Duration::seconds(1))
            .await
            .unwrap()
            .applied
            .len(),
        0
    );
    assert_eq!(outbox.state_of(identity).as_deref(), Some("applied"));
}

/// HSP-318 (M6-UAT-01): a new CVE does not rewrite the past. The prior ALLOW
/// stays in the history and a NEW DENY decision is written next to it that
/// names the decision it supersedes (its correlation is the prior id).
#[tokio::test(flavor = "multi_thread")]
async fn a_new_cve_writes_a_deny_that_supersedes_the_prior_allow_and_keeps_it() {
    let Some(endpoint) = endpoint() else {
        return;
    };
    let stack = stack(connect_to(&endpoint).await, "sup").await;
    // The admission carries an inventory document, so the durable
    // evidence writer must be wired: an inventory that is admitted is
    // persisted, not only projected.
    let records = Arc::new(
        DgraphEvidenceStore::open(stack.client.clone())
            .await
            .unwrap(),
    );
    let blobs_dir = tempfile::tempdir().unwrap();
    let blobs = Arc::new(hodei_hub::blob::FileBlobStore::new(blobs_dir.path()).unwrap());
    let stack = Stack {
        reactor: stack.reactor.with_inventory_writer(records, blobs),
        ..stack
    };
    let promoted = promote(&stack, "releases", false, None).await;
    let prior_id = promoted.grant.decision_id.clone();

    stack
        .reactor
        .admit_advisory(
            &stack.account,
            REGION,
            "releases",
            &promoted.digest,
            &osv(&stack.advisory_id),
            Some(INVENTORY),
        )
        .await
        .expect("the advisory is admitted over the graph authority");

    let history = stack
        .decisions
        .list_for_subject(&stack.account, &promoted.subject.to_string())
        .await
        .expect("the decisions of the subject read");

    // The prior ALLOW is still there, untouched.
    let prior = history
        .iter()
        .find(|decision| decision.id.as_str() == prior_id)
        .expect("the prior decision stays in the history");
    assert_eq!(prior.outcome, Outcome::Allow);
    assert!(prior.applied);

    // And a new DENY names it as the one it replaces.
    let superseding: Vec<_> = history
        .iter()
        .filter(|decision| decision.id.as_str() != prior_id)
        .collect();
    assert_eq!(superseding.len(), 1, "one new decision: {superseding:?}");
    let deny = superseding[0];
    assert_eq!(deny.outcome, Outcome::Deny);
    assert!(!deny.applied, "a DENY advances nothing");
    assert_eq!(
        deny.request.correlation_id, prior_id,
        "the new decision says which one it supersedes"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sweep_renews_the_lapsed_and_the_superseded_and_leaves_the_healthy_alone() {
    let Some(endpoint) = endpoint() else {
        return;
    };
    let stack = stack(connect_to(&endpoint).await, "swp").await;
    // An advisory that reaches nobody still materializes a route, which is
    // what makes the view of the account current: the subjects below are
    // then a verified zero, not an unknown.
    stack
        .reactor
        .admit_advisory(
            &stack.account,
            REGION,
            "bootstrap",
            &ContentDigest::of_bytes(b"f3b2-bootstrap"),
            &osv(&stack.advisory_id),
            None,
        )
        .await
        .expect("the bootstrap advisory is admitted");

    let lapsed = promote(&stack, "lapsed", true, None).await;
    let superseded = promote(&stack, "superseded", false, Some("0.0.1")).await;
    let healthy = promote(&stack, "healthy", false, None).await;
    assert!(
        active(&stack, &lapsed).await.is_none(),
        "the lapsed concession no longer serves"
    );

    let now = Utc::now();
    let swept = stack
        .reactor
        .sweep_stale_grants(now)
        .await
        .expect("the sweep reads the book through the port");
    assert!(swept.expired_reevaluated >= 1, "lapsed: {swept:?}");
    assert!(swept.superseded_reevaluated >= 1, "superseded: {swept:?}");
    assert!(swept.regenerated >= 2, "both were renewed: {swept:?}");

    // Renewed: a NEW decision backs the concession the plane computed.
    for promoted in [&lapsed, &superseded] {
        let renewed = stack
            .trust
            .grants_of(&stack.account, &promoted.repository)
            .await
            .expect("the book answers")
            .into_iter()
            .find(|grant| grant.decision_id != promoted.grant.decision_id)
            .unwrap_or_else(|| panic!("{} was not renewed", promoted.repository));
        assert_eq!(renewed.policy_version.as_deref(), Some(POLICY_VERSION));
        assert!(renewed.valid_until.is_some_and(|until| until > now));
        assert!(renewed.revoked_at.is_none());
    }
    // The healthy one was never reevaluated.
    let untouched = stack
        .trust
        .grants_of(&stack.account, &healthy.repository)
        .await
        .expect("the book answers");
    assert_eq!(untouched.len(), 1, "no second grant: {untouched:?}");
    assert_eq!(untouched[0].decision_id, healthy.grant.decision_id);

    // The same pass says nothing twice.
    let repeated = stack
        .reactor
        .sweep_stale_grants(now)
        .await
        .expect("the repeated sweep is answered");
    assert_eq!(repeated.expired_reevaluated, 0, "{repeated:?}");
    assert_eq!(repeated.superseded_reevaluated, 0, "{repeated:?}");
    assert!(repeated.already_said >= 2, "{repeated:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn reconciliation_reaches_deltas_after_the_first_page() {
    use hodei_evidence::RelationDeltaScan;
    use hodei_evidence_storage::DgraphDeltaLedger;
    use hodei_risk_storage::impact_view::Freshness;

    if endpoint().is_none() {
        assert_ne!(std::env::var("HODEI_REQUIRE_IT").as_deref(), Ok("1"));
        return;
    }
    let graph_tenant = graph_profile::GraphTenant::create();
    let graph = GraphClientConfig::from_toml_str(&graph_tenant.graph_toml())
        .expect("isolated graph configuration");
    let mut client = GraphClient::connect(graph).await.expect("connect");
    client.login().await.expect("login");
    ensure_ready(&client).await.expect("schema");
    let stack = stack(Arc::new(client), "page").await;
    let tenant = &stack.tenant;
    let mut filler = GraphChangeSet::empty()
        .with_cause("filler")
        .with_node(a_node(
            tenant,
            NodeKind::Component,
            "Component",
            "unrelated",
        ))
        .with_node(a_node(tenant, NodeKind::Evidence, "evidence", "filler"));
    for index in 0..513 {
        let name = format!("filler-{index}");
        filler = filler
            .with_node(a_node(tenant, NodeKind::Artifact, "Artifact", &name))
            .with_relation(GraphRelation::new(
                RelationType::Contains,
                hrn_of(tenant, "Artifact", &name),
                hrn_of(tenant, "Component", "unrelated"),
                tenant.clone(),
                EvidenceId::new("filler"),
                Utc::now(),
            ));
    }
    stack
        .frontier
        .apply_and_checkpoint(filler, &delivery_of(&stack, 0, "filler"))
        .await
        .expect("filler deltas");
    stack
        .frontier
        .apply_and_checkpoint(
            the_contains(&stack, "initial", 0),
            &delivery_of(&stack, 513, "initial"),
        )
        .await
        .expect("initial route");
    stack
        .view
        .rebuild_advisory(tenant, &stack.advisory)
        .await
        .expect("materialize route");
    let late = hrn_of(tenant, "Artifact", "app-1");
    stack
        .frontier
        .apply_and_checkpoint(
            the_contains(&stack, "late", 1),
            &delivery_of(&stack, 514, "late"),
        )
        .await
        .expect("late delta");
    let ledger = DgraphDeltaLedger::new(stack.frontier.clone());
    let all = ledger.scan(1024).await.expect("all deltas");
    assert!(
        all.len() > 512,
        "expected more than one page: {}",
        all.len()
    );
    assert!(
        all.iter().any(|delta| delta.cause == "late"),
        "late delta exists"
    );
    let first = ledger.scan(512).await.expect("first page");
    assert_eq!(first.len(), 512, "the first page is full");
    assert!(
        first.iter().all(|delta| delta.cause == "filler"),
        "late and initial deltas must be outside the first page"
    );
    assert!(
        stack
            .view
            .rows_reaching(tenant, &late)
            .await
            .expect("view before pass")
            .is_empty(),
        "the view starts behind"
    );
    // Pass 1: ONE call, no concurrency. The bounded first page digests
    // the fillers and stops there: the checkpoint moves exactly once,
    // the cursor names where the page stopped, and the view of the
    // late route is STILL behind — a page never jumps ahead of itself.
    stack
        .reactor
        .reconcile_impact_view()
        .await
        .expect("first reconciliation");
    let (revision, cursor) = stack
        .frontier
        .reconciliation_position()
        .await
        .expect("durable cursor");
    assert_eq!(revision, 1, "one committed page moves the checkpoint once");
    assert!(
        !cursor.is_empty(),
        "the cursor names where the page stopped"
    );
    assert!(
        stack
            .view
            .rows_reaching(tenant, &late)
            .await
            .expect("view after the first pass")
            .is_empty(),
        "the bounded first page must not jump ahead of the late delta"
    );

    // Pass 2: a reactor reconstructed from NOTHING but the graph reads
    // the same durable cursor and converges from it.
    let evidence = Arc::new(DgraphEvidenceReader::new(Arc::new(
        DgraphEvidenceStore::open(stack.client.clone())
            .await
            .expect("evidence store"),
    )));
    let catalog: Arc<dyn AdvisoryCatalog> = Arc::new(MemoryCatalog::new([(
        stack.advisory.to_string(),
        AdvisorySeverity::Critical,
    )]));
    let restarted = VulnerabilityReactor::over_dgraph(DgraphReactorParts {
        client: stack.client.clone(),
        namespace: format!("f3b2-{}", stack.account),
        trust: stack.trust.clone(),
        decisions: stack.decisions.clone(),
        plane: stack.plane.clone(),
        evidence,
        risk_facts: Arc::new(DgraphRiskFacts::new(stack.view.clone(), catalog)),
        limits: InvestigationConfig::default(),
    })
    .await
    .expect("reconstruct reactor");
    restarted
        .reconcile_impact_view()
        .await
        .expect("reconcile after reconstruction");

    // The full impact view contract of the converged subject.
    let rows = stack.view.rows_reaching(tenant, &late).await.expect("view");
    assert_eq!(
        rows.len(),
        1,
        "the late delta must eventually update the view: {rows:?}"
    );
    assert_eq!(rows[0].advisory, stack.advisory.to_string());
    assert_eq!(rows[0].depth, 1);
    assert!(
        stack
            .view
            .is_current(tenant)
            .await
            .expect("the freshness answers"),
        "the view of the tenant is current with the ledger"
    );
    let answer = stack
        .view
        .serve_impact(tenant, &stack.advisory)
        .await
        .expect("the impact answer");
    assert_eq!(
        answer.freshness,
        Freshness::Current,
        "a converged view serves as current: {:?}",
        answer.freshness
    );
    for (subject, depth) in [
        (hrn_of(tenant, "Artifact", "app-0").to_string(), 1usize),
        (hrn_of(tenant, "Artifact", "app-1").to_string(), 1),
    ] {
        let matched: Vec<usize> = answer
            .subjects
            .iter()
            .enumerate()
            .filter_map(|(index, path)| (path.subject == subject).then_some(index))
            .collect();
        assert_eq!(
            matched.len(),
            1,
            "the subject {subject} is answered exactly once: {:?}",
            answer.subjects
        );
        assert_eq!(
            answer.subjects[matched[0]].depth, depth,
            "the depth of {subject} is the walked one"
        );
    }
    let mut seen: Vec<&str> = answer
        .subjects
        .iter()
        .map(|path| path.subject.as_str())
        .collect();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(
        seen.len(),
        answer.subjects.len(),
        "no subject is answered twice: {:?}",
        answer.subjects
    );
    let facts = stack
        .facts
        .risk_facts(tenant, &late)
        .await
        .expect("the facts answer");
    assert!(
        facts.established && facts.critical_reachable == 1,
        "the facts of the converged subject are measured: {facts:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reconciliation_cursor_retries_ties_and_wraps_for_earlier_inserts() {
    use hodei_evidence::RelationDeltaScan;
    use hodei_evidence_storage::DgraphDeltaLedger;

    if let Ok(graph) = std::env::var("HODEI_TEST_RECONCILE_GRAPH") {
        let graph = GraphClientConfig::from_toml_str(&graph).expect("child graph config");
        let mut client = GraphClient::connect(graph).await.expect("child connect");
        client.login().await.expect("child login");
        let namespace = std::env::var("HODEI_TEST_RECONCILE_NAMESPACE").expect("child namespace");
        let frontier = DgraphProjectionFrontier::open(Arc::new(client), &namespace)
            .await
            .expect("child frontier");
        let ledger = DgraphDeltaLedger::new(Arc::new(frontier));
        let expected: (u64, String) = serde_json::from_str(
            &std::env::var("HODEI_TEST_RECONCILE_EXPECTED").expect("child expected cursor"),
        )
        .expect("child cursor");
        assert_eq!(
            ledger
                .reconciliation_position()
                .await
                .expect("child durable cursor"),
            expected
        );
        // The restored cursor is not just readable: it serves the real
        // next step of the story, the delta that follows where the
        // previous process stopped, and the same step twice — a retry
        // without an ACK re-reads what it stopped at.
        let (page, next) = ledger
            .reconciliation_page(&expected.1, 1)
            .await
            .expect("child page from the restored cursor");
        assert_eq!(page.len(), 1, "the restored cursor serves one delta");
        assert!(
            page[0].cause == "first" || page[0].cause == "second",
            "the restored cursor serves the seeded story: {}",
            page[0].cause
        );
        let (again, again_next) = ledger
            .reconciliation_page(&expected.1, 1)
            .await
            .expect("child page retry");
        assert_eq!(page[0].cause, again[0].cause, "the same step twice");
        assert_eq!(next, again_next, "the same continuation twice");
        let (_, saved_seq, _): (String, u64, String) =
            serde_json::from_str(&expected.1).expect("child saved cursor fields");
        let (_, seq, _): (String, u64, String) =
            serde_json::from_str(&next).expect("child cursor fields");
        assert!(
            seq >= saved_seq,
            "the served step is past the committed page: {next}"
        );
        return;
    }
    if endpoint().is_none() {
        assert_ne!(std::env::var("HODEI_REQUIRE_IT").as_deref(), Ok("1"));
        return;
    }
    let graph_tenant = graph_profile::GraphTenant::create();
    let graph = GraphClientConfig::from_toml_str(&graph_tenant.graph_toml()).expect("graph config");
    let mut client = GraphClient::connect(graph).await.expect("connect");
    client.login().await.expect("login");
    ensure_ready(&client).await.expect("schema");
    let stack = stack(Arc::new(client), "cursor").await;
    for _ in 0..2 {
        assert_eq!(
            stack
                .reactor
                .reconcile_impact_view()
                .await
                .expect("empty pass"),
            0
        );
    }
    assert_eq!(
        stack
            .frontier
            .reconciliation_position()
            .await
            .expect("empty cursor"),
        (0, String::new()),
        "empty passes must not advance the checkpoint"
    );
    for (position, cause, index) in [(0, "first", 0), (1, "second", 1)] {
        stack
            .frontier
            .apply_and_checkpoint(
                the_contains(&stack, cause, index),
                &delivery_of(&stack, position, cause),
            )
            .await
            .expect("seed delta");
    }
    let ledger = DgraphDeltaLedger::new(stack.frontier.clone());
    let (revision, position) = ledger
        .reconciliation_position()
        .await
        .expect("initial position");
    let first = ledger
        .reconciliation_page(&position, 1)
        .await
        .expect("first page");
    assert_eq!(first.0.len(), 1);
    assert_eq!(
        ledger
            .reconciliation_page(&position, 1)
            .await
            .expect("retry without ack"),
        first
    );
    assert!(
        ledger
            .reconciliation_page("invalid cursor", 1)
            .await
            .is_err()
    );
    assert_eq!(
        ledger
            .reconciliation_position()
            .await
            .expect("position after failure"),
        (revision, position)
    );
    ledger
        .advance_reconciliation(revision, &first.1)
        .await
        .expect("commit first page");
    let mut saved = ledger
        .reconciliation_position()
        .await
        .expect("saved position");
    ledger
        .advance_reconciliation(revision, "stale")
        .await
        .expect("stale ack is harmless");
    assert_eq!(
        ledger
            .reconciliation_position()
            .await
            .expect("unchanged position"),
        saved
    );
    let (_, mut seq, _): (String, u64, String) =
        serde_json::from_str(&saved.1).expect("first cursor");
    while seq < 2 {
        let (_, next) = ledger
            .reconciliation_page(&saved.1, 1)
            .await
            .expect("advance page");
        assert!(!next.is_empty());
        ledger
            .advance_reconciliation(saved.0, &next)
            .await
            .expect("advance cursor");
        saved = ledger
            .reconciliation_position()
            .await
            .expect("advanced cursor");
        (_, seq, _) = serde_json::from_str::<(String, u64, String)>(&saved.1)
            .expect("advanced cursor fields");
    }
    let child = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            "reconciliation_cursor_retries_ties_and_wraps_for_earlier_inserts",
            "--nocapture",
        ])
        .env("HODEI_TEST_RECONCILE_GRAPH", graph_tenant.graph_toml())
        .env(
            "HODEI_TEST_RECONCILE_NAMESPACE",
            format!("f3b2-{}", stack.account),
        )
        .env(
            "HODEI_TEST_RECONCILE_EXPECTED",
            serde_json::to_string(&saved).expect("serialize cursor"),
        )
        .output()
        .expect("run child process");
    assert!(
        child.status.success(),
        "a new process must recover the committed cursor"
    );
    assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
    let mut inserted_delivery = delivery_of(&stack, 0, "inserted");
    inserted_delivery.stream_id.push_str("-other");
    stack
        .frontier
        .apply_and_checkpoint(the_contains(&stack, "inserted", 2), &inserted_delivery)
        .await
        .expect("insert earlier delta");
    let (ahead, _) = ledger
        .reconciliation_page(&saved.1, 512)
        .await
        .expect("remaining page");
    assert!(
        ahead.iter().all(|delta| delta.cause != "inserted"),
        "inserted delta must be behind the cursor"
    );
    let reopened = DgraphDeltaLedger::new(Arc::new(
        DgraphProjectionFrontier::open(stack.client.clone(), &format!("f3b2-{}", stack.account))
            .await
            .expect("reopen frontier"),
    ));
    assert_eq!(
        reopened
            .reconciliation_position()
            .await
            .expect("durable cursor"),
        saved
    );
    let before = stack
        .client
        .execute_dql("{ q(func: type(HodeiOperation)) { uid } }")
        .await
        .expect("read operation records")
        .json["q"]
        .as_array()
        .expect("operation rows")
        .len();
    let mut seen = std::collections::BTreeSet::new();
    let mut seqs = Vec::new();
    for _ in 0..12 {
        let (revision, position) = reopened.reconciliation_position().await.expect("position");
        let (page, next) = reopened
            .reconciliation_page(&position, 1)
            .await
            .expect("page");
        if let Some(delta) = page.first() {
            seen.insert(delta.cause.clone());
            let (_, seq, _): (String, u64, String) = serde_json::from_str(&next).expect("cursor");
            seqs.push(seq);
        }
        reopened
            .advance_reconciliation(revision, &next)
            .await
            .expect("commit page");
        if seen.contains("first")
            && seen.contains("second")
            && seen.contains("inserted")
            && next.is_empty()
        {
            break;
        }
    }
    assert!(
        seen.contains("first") && seen.contains("second") && seen.contains("inserted"),
        "all deltas are revisited: {seen:?}"
    );
    assert!(
        seqs.windows(2).any(|window| window[0] == window[1]),
        "equal sequence values are not skipped: {seqs:?}"
    );
    let after = stack
        .client
        .execute_dql("{ q(func: type(HodeiOperation)) { uid } }")
        .await
        .expect("read operation records")
        .json["q"]
        .as_array()
        .expect("operation rows")
        .len();
    assert_eq!(
        before, after,
        "revisiting pages must not add operation records"
    );
    let scope = format!("checkpoint|f3b2-{}|impact-reconciler/all", stack.account);
    let response = stack
        .client
        .execute_dql(&format!(
            "{{ q(func: eq(hodei.operation.scope, {})) {{ uid }} }}",
            hodei_graph_client::dql_string(&scope)
        ))
        .await
        .expect("read reconciliation markers");
    assert!(
        response.json["q"]
            .as_array()
            .expect("marker rows")
            .is_empty(),
        "revisiting history must not accumulate operation markers"
    );
    let namespace = format!("race-{}", stack.account);
    let left = DgraphProjectionFrontier::open(stack.client.clone(), &namespace)
        .await
        .expect("left frontier");
    let right = DgraphProjectionFrontier::open(stack.client.clone(), &namespace)
        .await
        .expect("right frontier");
    for revision in 0..20 {
        let a = format!("left-{revision}");
        let b = format!("right-{revision}");
        let (one, two) = tokio::join!(
            left.advance_reconciliation(revision, &a),
            right.advance_reconciliation(revision, &b)
        );
        one.expect("left confirmation");
        two.expect("right confirmation");
        let (observed, cursor) = left
            .reconciliation_position()
            .await
            .expect("raced checkpoint");
        assert_eq!(observed, revision + 1);
        assert!(cursor == a || cursor == b, "only one contender can commit");
    }

    // Schema purity and boundedness, after every wrap, revisit and
    // raced advance: a checkpoint node carries ONLY the predicates its
    // type declares, the reconciliation scope holds exactly ONE guard
    // node, and the raced advances added no operation markers.
    let checkpoints = stack
        .client
        .execute_dql("{ q(func: type(HodeiCheckpoint)) { hodei.guard.token } }")
        .await
        .expect("read checkpoint nodes");
    for node in checkpoints.json["q"].as_array().expect("checkpoint rows") {
        assert!(
            node.get("hodei.guard.token").is_none(),
            "a checkpoint node carries a guard token: {node}"
        );
    }
    let guard_key = format!("checkpoint|f3b2-{}|impact-reconciler/all", stack.account);
    let guards = stack
        .client
        .execute_dql(&format!(
            "{{ q(func: eq(hodei.guard.key, {})) {{ uid }} }}",
            hodei_graph_client::dql_string(&guard_key)
        ))
        .await
        .expect("read the reconciliation guard")
        .json["q"]
        .as_array()
        .expect("guard rows")
        .len();
    assert_eq!(
        guards, 1,
        "the reconciliation scope holds exactly one guard node"
    );
    let final_operations = stack
        .client
        .execute_dql("{ q(func: type(HodeiOperation)) { uid } }")
        .await
        .expect("read operation records")
        .json["q"]
        .as_array()
        .expect("operation rows")
        .len();
    assert_eq!(
        final_operations, after,
        "the raced advances add no operation markers"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_reconciliation_brings_the_view_up_to_the_deltas_of_the_graph() {
    if endpoint().is_none() {
        assert_ne!(std::env::var("HODEI_REQUIRE_IT").as_deref(), Ok("1"));
        return;
    }
    let graph_tenant = graph_profile::GraphTenant::create();
    let graph = GraphClientConfig::from_toml_str(&graph_tenant.graph_toml())
        .expect("isolated graph configuration");
    let mut client = GraphClient::connect(graph).await.expect("connect");
    client.login().await.expect("login");
    ensure_ready(&client).await.expect("schema");
    let stack = stack(Arc::new(client), "rec").await;
    stack
        .frontier
        .apply_and_checkpoint(
            the_contains(&stack, "evt-a", 0),
            &delivery_of(&stack, 0, "evt-a"),
        )
        .await
        .expect("the first artifact goes through the frontier");
    stack
        .view
        .rebuild_advisory(&stack.tenant, &stack.advisory)
        .await
        .expect("the route is materialized");
    let late = hrn_of(&stack.tenant, "Artifact", "app-1");
    stack
        .frontier
        .apply_and_checkpoint(
            the_contains(&stack, "evt-b", 1),
            &delivery_of(&stack, 1, "evt-b"),
        )
        .await
        .expect("the second artifact goes through the frontier");
    assert!(
        stack
            .view
            .rows_reaching(&stack.tenant, &late)
            .await
            .expect("the view answers")
            .is_empty(),
        "the view is behind the graph until the pass runs"
    );

    let applied = stack
        .reactor
        .reconcile_impact_view()
        .await
        .expect("the reconciliation reads the deltas through the port");
    assert!(applied >= 1, "at least one route was recomputed: {applied}");
    let rows = stack
        .view
        .rows_reaching(&stack.tenant, &late)
        .await
        .expect("the view answers");
    assert_eq!(rows.len(), 1, "the view caught up: {rows:?}");
    let facts = stack
        .facts
        .risk_facts(&stack.tenant, &late)
        .await
        .expect("the facts answer");
    assert!(
        facts.established && facts.critical_reachable == 1,
        "{facts:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_case_sink_never_lets_an_account_write_into_another_one() {
    let Some(endpoint) = endpoint() else {
        return;
    };
    let client = connect_to(&endpoint).await;
    let suffix = nonce();
    let mine = format!("mine{}", &suffix[suffix.len() - 10..]);
    let theirs = format!("other{}", &suffix[suffix.len() - 10..]);
    let tenant_of = |account: &str| {
        Hrn::from_string(&format!(
            "hrn:hodei:artifacts:{REGION}:{account}:artifact/{account}"
        ))
        .expect("a tenant HRN")
    };
    let opener = client.clone();
    let sink = PerTenantCaseSink::new(InvestigationConfig::default(), move |tenant| {
        Arc::new(DgraphSecurityCaseStore::new(opener.clone(), tenant.clone()))
    });
    let advisory = |account: &str| {
        format!("hrn:hodei:artifacts:{REGION}:{account}:Vulnerability/GHSA-sink-{account}")
    };
    let subject_of = |account: &str| ImpactedSubject {
        subject: format!("hrn:hodei:artifacts:{REGION}:{account}:artifact/app"),
        deployment: None,
        depth: 1,
    };

    let id = sink
        .open_or_update(&advisory(&mine), &[subject_of(&mine)], Utc::now())
        .await
        .expect("the case is opened in the store of its account");
    assert!(
        DgraphSecurityCaseStore::new(client.clone(), tenant_of(&mine))
            .get(&id)
            .await
            .expect("the store answers")
            .is_some()
    );
    assert!(
        DgraphSecurityCaseStore::new(client.clone(), tenant_of(&theirs))
            .get(&id)
            .await
            .expect("the store answers")
            .is_none(),
        "the other account never sees the case"
    );

    // The other account's advisory lands in the store of THAT account.
    let their_id = sink
        .open_or_update(&advisory(&theirs), &[subject_of(&theirs)], Utc::now())
        .await
        .expect("the case of the other account is opened in its own store");
    assert!(
        DgraphSecurityCaseStore::new(client.clone(), tenant_of(&theirs))
            .get(&their_id)
            .await
            .expect("the store answers")
            .is_some()
    );
    assert!(
        DgraphSecurityCaseStore::new(client.clone(), tenant_of(&mine))
            .get(&their_id)
            .await
            .expect("the store answers")
            .is_none(),
        "the case of one account is not in the store of the other"
    );

    // An advisory of one account that names a subject of another is refused.
    assert!(
        sink.open_or_update(&advisory(&mine), &[subject_of(&theirs)], Utc::now())
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn with_the_alpha_unreachable_every_entry_fails_closed_and_writes_nothing() {
    let Some(endpoint) = endpoint() else {
        return;
    };
    let mut relay = Relay::to(endpoint.clone()).await;
    let through_relay = connect_to(&relay.endpoint).await;
    let stack = stack(through_relay, "dwn").await;
    let promoted = promote(&stack, "releases", false, None).await;
    let direct = connect_to(&endpoint).await;

    relay.cut();

    let admission = stack
        .reactor
        .admit_advisory(
            &stack.account,
            REGION,
            "releases",
            &promoted.digest,
            &osv(&stack.advisory_id),
            Some(INVENTORY),
        )
        .await;
    assert!(
        matches!(admission, Err(ReactorError::Unavailable(_))),
        "an admission with the alpha down is an error, got {admission:?}"
    );
    assert!(
        matches!(
            stack.reactor.sweep_stale_grants(Utc::now()).await,
            Err(ReactorError::Unavailable(_))
        ),
        "the sweep fails closed"
    );
    assert!(
        matches!(
            stack.reactor.reconcile_impact_view().await,
            Err(ReactorError::Unavailable(_))
        ),
        "the reconciliation fails closed"
    );

    // Nothing was written: no case, and the concession still stands.
    assert!(
        DgraphSecurityCaseStore::new(direct.clone(), stack.tenant.clone())
            .get(&SecurityCase::id_for(&stack.advisory.to_string()))
            .await
            .expect("the store answers")
            .is_none(),
        "no case was opened"
    );
    let book = DgraphTrustStore::open(
        direct,
        Tenant::new(&format!("f3b2-check-{}", stack.account)).expect("the namespace validates"),
    )
    .await
    .expect("the book opens");
    assert!(
        book.active_grant(
            &stack.account,
            &promoted.repository,
            &promoted.digest,
            Utc::now()
        )
        .await
        .expect("the book answers")
        .is_some(),
        "an outage never revokes a concession"
    );
}

/// Saves (as the editor) and activates (as the approver) a revision of the
/// IT policy for `account`; the revision only differs by its version.
async fn activate_version(
    lifecycle: &Arc<dyn hodei_trust_policy::LifecycleStore>,
    account: &str,
    version: &str,
    expected_head: Option<u64>,
) -> u64 {
    let policy = TrustPolicy::new(
        POLICY_ID,
        version,
        vec![Requirement::denying(
            RequirementKind::NoReachableCriticalVulnerability,
        )],
    );
    let revision = lifecycle
        .save(account, policy, "editor", "it", Utc::now())
        .await
        .expect("the revision is saved");
    lifecycle
        .activate(
            account,
            POLICY_ID,
            revision.sequence,
            expected_head,
            "approver",
            "it",
            Utc::now(),
        )
        .await
        .expect("the revision is activated")
        .sequence
}

/// HSP-321: with the per-account plane, the drift of the sweep is judged
/// against the policy of the account of each grant. Two accounts decided
/// under their version 1; only one activates version 2: only ITS grant
/// drifts and is renewed, the other's is left alone.
#[tokio::test(flavor = "multi_thread")]
async fn the_sweep_drifts_only_the_grants_of_the_account_whose_policy_changed() {
    let Some(endpoint) = endpoint() else {
        return;
    };
    let client = connect_to(&endpoint).await;
    let lifecycle: Arc<dyn hodei_trust_policy::LifecycleStore> = Arc::new(
        hodei_trust_policy_storage::DgraphLifecycleStore::open(
            client.clone(),
            hodei_trust_policy::lifecycle::SeparationPolicy::required(),
        )
        .await
        .expect("the lifecycle opens"),
    );
    let stack = stack_with(client, "drf", Some(lifecycle.clone())).await;
    let changed = stack.account.clone();
    let other = format!("{changed}b");

    let changed_head = activate_version(&lifecycle, &changed, "1", None).await;
    activate_version(&lifecycle, &other, "1", None).await;
    stack
        .reactor
        .admit_advisory(
            &changed,
            REGION,
            "bootstrap",
            &ContentDigest::of_bytes(b"f3b2-bootstrap"),
            &osv(&stack.advisory_id),
            None,
        )
        .await
        .expect("the bootstrap advisory is admitted");

    let on_changed = promote_in(&stack, &changed, "drifting", false, None).await;
    let on_other = promote_in(&stack, &other, "steady", false, None).await;
    assert_eq!(on_changed.grant.policy_version.as_deref(), Some("1"));
    assert_eq!(on_other.grant.policy_version.as_deref(), Some("1"));

    // Only `changed` activates version 2.
    activate_version(&lifecycle, &changed, "2", Some(changed_head)).await;

    let swept = stack
        .reactor
        .sweep_stale_grants(Utc::now())
        .await
        .expect("the sweep reads the book through the port");
    assert!(swept.superseded_reevaluated >= 1, "drift: {swept:?}");

    let renewed = stack
        .trust
        .grants_of(&changed, "drifting")
        .await
        .expect("the book answers")
        .into_iter()
        .find(|grant| grant.decision_id != on_changed.grant.decision_id)
        .expect("the grant of the account whose policy changed was renewed");
    assert_eq!(renewed.policy_version.as_deref(), Some("2"));

    let untouched = stack
        .trust
        .grants_of(&other, "steady")
        .await
        .expect("the book answers");
    assert_eq!(untouched.len(), 1, "no second grant: {untouched:?}");
    assert_eq!(untouched[0].decision_id, on_other.grant.decision_id);
    assert_eq!(untouched[0].policy_version.as_deref(), Some("1"));
}

/// One artifact that holds the shared vulnerable component, with its
/// cause: the same shape the suite seeds for a stack's own tenant,
/// parameterized for any tenant of the test.
fn contains_change(tenant: &Hrn, advisory: &Hrn, cause: &str, index: usize) -> GraphChangeSet {
    let evidence = EvidenceId::new(format!("ev-{cause}-{index}"));
    let shared = EvidenceId::new(format!("ev-shared-{cause}-{index}"));
    GraphChangeSet::empty()
        .with_cause(cause)
        .with_node(a_node(
            tenant,
            NodeKind::Component,
            "Component",
            "lib-shared",
        ))
        .with_node(GraphNode::new(
            advisory.clone(),
            tenant.clone(),
            NodeKind::Vulnerability,
            Utc::now(),
        ))
        .with_node(a_node(
            tenant,
            NodeKind::Artifact,
            "Artifact",
            &format!("app-{index}"),
        ))
        .with_node(a_node(
            tenant,
            NodeKind::Evidence,
            "evidence",
            &format!("ev-{cause}-{index}"),
        ))
        .with_node(a_node(
            tenant,
            NodeKind::Evidence,
            "evidence",
            &format!("ev-shared-{cause}-{index}"),
        ))
        .with_relation(GraphRelation::new(
            RelationType::Contains,
            hrn_of(tenant, "Artifact", &format!("app-{index}")),
            hrn_of(tenant, "Component", "lib-shared"),
            tenant.clone(),
            evidence,
            Utc::now(),
        ))
        .with_relation(GraphRelation::new(
            RelationType::AffectedBy,
            hrn_of(tenant, "Component", "lib-shared"),
            advisory.clone(),
            tenant.clone(),
            shared,
            Utc::now(),
        ))
}

/// The ports of the cycle over the Dgraph adapters, with the view and
/// the risk facts a test wants to substitute: the real deltas, grants,
/// decisions and outbox of the stack stay in place.
async fn reactor_ports(
    stack: &Stack,
    view: Arc<dyn ImpactMaterializer>,
    risk_facts: Arc<dyn RiskFactsReader>,
) -> ReactorPorts {
    let graph: Arc<dyn GraphWriter> = Arc::new(DgraphGraphStore::new(stack.client.clone()));
    let intents = Arc::new(
        DgraphIntentStore::open(stack.client.clone())
            .await
            .expect("the intent store opens"),
    );
    let limits = InvestigationConfig::default();
    let case_client = stack.client.clone();
    ReactorPorts {
        graph,
        blast_radius: Arc::new(DgraphBlastRadius::new(
            Arc::new(DgraphGraphStore::new(stack.client.clone())),
            GraphReadLimits::probe(),
        )),
        view,
        deltas: Arc::new(hodei_evidence_storage::DgraphDeltaLedger::new(
            stack.frontier.clone(),
        )),
        grants: stack.trust.clone(),
        execution: intents.clone(),
        outbox: intents,
        cases: Arc::new(PerTenantCaseSink::new(limits.clone(), move |tenant| {
            Arc::new(DgraphSecurityCaseStore::new(
                case_client.clone(),
                tenant.clone(),
            ))
        })),
        decisions: stack.decisions.clone(),
        plane: stack.plane.clone(),
        ledger: stack.trust.clone(),
        evidence: Arc::new(DgraphEvidenceReader::new(Arc::new(
            DgraphEvidenceStore::open(stack.client.clone())
                .await
                .expect("the evidence store opens"),
        ))),
        risk_facts,
        limits,
    }
}

/// The view that can fail ONCE and stall each apply a little: a
/// fault-injection wrapper around the REAL impact adapter. Everything
/// delegates, so the test measures the cycle over the real engine, not
/// over a toy.
struct FaultyMaterializer {
    inner: Arc<DgraphImpactView>,
    /// The 1-based `apply_delta` call that fails; zero disarms.
    fail_on: AtomicUsize,
    calls: AtomicUsize,
    /// The stall every `apply_delta` runs before delegating, so a
    /// concurrent race holds both contenders on the same pre-read.
    stall: Option<std::time::Duration>,
}

impl FaultyMaterializer {
    fn armed(inner: Arc<DgraphImpactView>, fail_on: usize) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fail_on: AtomicUsize::new(fail_on),
            calls: AtomicUsize::new(0),
            stall: None,
        })
    }

    fn stalled(inner: Arc<DgraphImpactView>, stall: std::time::Duration) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fail_on: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
            stall: Some(stall),
        })
    }

    fn disarm(&self) {
        self.fail_on.store(0, Ordering::SeqCst);
    }
}

#[async_trait]
impl ImpactMaterializer for FaultyMaterializer {
    async fn rebuild_advisory(
        &self,
        tenant: &Hrn,
        advisory: &Hrn,
    ) -> Result<ImpactSnapshot, String> {
        self.inner.rebuild_advisory(tenant, advisory).await
    }

    async fn invalidated_by(&self, delta: &RelationDelta) -> Result<Vec<Hrn>, String> {
        self.inner.invalidated_by(delta).await
    }

    async fn apply_delta(&self, delta: &RelationDelta) -> Result<Vec<Hrn>, String> {
        if let Some(stall) = self.stall {
            tokio::time::sleep(stall).await;
        }
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.fail_on.load(Ordering::SeqCst) == call {
            return Err(format!(
                "injected failure on the apply of the '{}' delta",
                delta.cause
            ));
        }
        self.inner.apply_delta(delta).await
    }
}

/// AC of the reconciliation across tenants: TWO distinct tenants share
/// one namespace, the passes walk the stored order ACROSS the tenant
/// boundary, a delta inserted behind the cursor is visited by the wrap,
/// and both impact views converge with strict isolation.
#[tokio::test(flavor = "multi_thread")]
async fn reconciliation_walks_across_tenants_wraps_and_stays_isolated() {
    use hodei_evidence::RelationDeltaScan;
    use hodei_evidence_storage::DgraphDeltaLedger;
    use hodei_risk_storage::impact_view::{Freshness, ImpactReadError};

    if endpoint().is_none() {
        assert_ne!(std::env::var("HODEI_REQUIRE_IT").as_deref(), Ok("1"));
        return;
    }
    let graph_tenant = graph_profile::GraphTenant::create();
    let graph = GraphClientConfig::from_toml_str(&graph_tenant.graph_toml())
        .expect("isolated graph configuration");
    let mut client = GraphClient::connect(graph).await.expect("connect");
    client.login().await.expect("login");
    ensure_ready(&client).await.expect("schema");
    let stack = stack(Arc::new(client), "mult").await;
    let tenant_a = stack.tenant.clone();
    let advisory_a = stack.advisory.clone();
    // The second tenant of the SAME namespace: an account that sorts
    // strictly after the stack's own, so the stored delta order is
    // tenant-a first and tenant-b second.
    let tenant_b = Hrn::from_string(&format!(
        "hrn:hodei:artifacts:{REGION}:{}z:artifact/{}z",
        stack.account, stack.account
    ))
    .expect("a tenant HRN");
    assert!(
        tenant_a.to_string() < tenant_b.to_string(),
        "the test needs the ordered tenants: {} vs {}",
        tenant_a,
        tenant_b
    );
    let advisory_b = vulnerability_hrn(&tenant_b, &format!("GHSA-f3b2-{}z", stack.account));

    let delivery = |stream: String, position: u64, event: &str| ProjectionDelivery {
        consumer: "graph-projector".to_owned(),
        stream_id: stream,
        position,
        event_id: event.to_owned(),
    };
    let stream_a = format!("tenant-{}-a", stack.account);
    let stream_b = format!("tenant-{}-b", stack.account);
    stack
        .frontier
        .apply_and_checkpoint(
            contains_change(&tenant_a, &advisory_a, "a-initial", 0),
            &delivery(stream_a.clone(), 0, "a-initial"),
        )
        .await
        .expect("tenant-a route deltas");
    stack
        .frontier
        .apply_and_checkpoint(
            contains_change(&tenant_b, &advisory_b, "b-initial", 0),
            &delivery(stream_b.clone(), 0, "b-initial"),
        )
        .await
        .expect("tenant-b route deltas");
    stack
        .view
        .rebuild_advisory(&tenant_a, &advisory_a)
        .await
        .expect("the route of tenant-a is materialized");
    stack
        .view
        .rebuild_advisory(&tenant_b, &advisory_b)
        .await
        .expect("the route of tenant-b is materialized");

    // Page by page, quota one, across the tenant boundary: the stored
    // order walks tenant-a's story first and then crosses into
    // tenant-b's, which is the `gt(hodei.delta.tenant, ...)` half of
    // the cursor proven against the real server.
    let ledger = DgraphDeltaLedger::new(stack.frontier.clone());
    let mut cursor = String::new();
    let mut walked: Vec<(String, String)> = Vec::new();
    for _ in 0..4 {
        let (revision, position) = ledger
            .reconciliation_position()
            .await
            .expect("the durable position");
        let (page, next) = ledger
            .reconciliation_page(&position, 1)
            .await
            .expect("one-delta page");
        assert_eq!(page.len(), 1, "quota one serves exactly one delta");
        walked.push((page[0].tenant.to_string(), page[0].cause.clone()));
        ledger
            .advance_reconciliation(revision, &next)
            .await
            .expect("commit the page");
        cursor = next;
    }
    assert_eq!(walked.len(), 4, "both stories were walked: {walked:?}");
    assert!(
        walked[..2]
            .iter()
            .all(|(tenant, _)| *tenant == tenant_a.to_string()),
        "the first deltas are tenant-a's: {walked:?}"
    );
    assert!(
        walked[2..]
            .iter()
            .all(|(tenant, _)| *tenant == tenant_b.to_string()),
        "the pass crossed the tenant boundary on the stored order: {walked:?}"
    );

    // A new tenant-a delta lands BEHIND the cursor: the cursor sits on
    // tenant-b, and the total order cannot jump back to tenant-a.
    let late_a = hrn_of(&tenant_a, "Artifact", "app-1");
    stack
        .frontier
        .apply_and_checkpoint(
            contains_change(&tenant_a, &advisory_a, "a-late", 1),
            &delivery(stream_a.clone(), 1, "a-late"),
        )
        .await
        .expect("late tenant-a delta");
    let (ahead, _) = ledger
        .reconciliation_page(&cursor, 512)
        .await
        .expect("the page after the boundary");
    assert!(
        ahead.iter().all(|delta| delta.cause != "a-late"),
        "the tenant-a insert is behind the cursor on tenant-b: {ahead:?}"
    );
    assert!(
        ledger
            .scan(512)
            .await
            .expect("the whole story")
            .iter()
            .any(|delta| delta.cause == "a-late"),
        "the late delta is part of the story"
    );

    // Bounded passes: the empty page wraps the cursor, and the wrapped
    // pass visits tenant-a again and converges its impact view.
    for _ in 0..5 {
        stack
            .reactor
            .reconcile_impact_view()
            .await
            .expect("the wrap passes reconcile");
        if stack
            .view
            .rows_reaching(&tenant_a, &late_a)
            .await
            .expect("the view of tenant-a")
            .len()
            == 1
        {
            break;
        }
    }
    let subject_b = hrn_of(&tenant_b, "Artifact", "app-0");
    assert_eq!(
        stack
            .view
            .rows_reaching(&tenant_a, &late_a)
            .await
            .expect("the view of tenant-a")
            .len(),
        1,
        "the wrapped pass converged the behind insert"
    );
    assert_eq!(
        stack
            .view
            .rows_reaching(&tenant_b, &subject_b)
            .await
            .expect("the view of tenant-b")
            .len(),
        1,
        "tenant-b converged cleanly, exactly one row"
    );
    assert!(
        stack
            .view
            .is_current(&tenant_a)
            .await
            .expect("the freshness of tenant-a"),
        "the view of tenant-a is current with its ledger"
    );
    assert!(
        stack
            .view
            .is_current(&tenant_b)
            .await
            .expect("the freshness of tenant-b"),
        "the view of tenant-b is current with its ledger"
    );
    let answer_a = stack
        .view
        .serve_impact(&tenant_a, &advisory_a)
        .await
        .expect("the answer of tenant-a");
    assert_eq!(
        answer_a.freshness,
        Freshness::Current,
        "a converged view serves as current: {:?}",
        answer_a.freshness
    );
    assert!(
        answer_a
            .subjects
            .iter()
            .any(|path| path.subject == late_a.to_string() && path.depth == 1),
        "the late subject is answered at its walked depth: {:?}",
        answer_a.subjects
    );
    let answer_b = stack
        .view
        .serve_impact(&tenant_b, &advisory_b)
        .await
        .expect("the answer of tenant-b");
    assert_eq!(
        answer_b.freshness,
        Freshness::Current,
        "tenant-b's view serves as current: {:?}",
        answer_b.freshness
    );
    // Strict isolation: a reached subject of tenant-b answers EMPTY
    // through tenant-a, and tenant-b's advisory is a closed door there.
    assert!(
        stack
            .view
            .rows_reaching(&tenant_a, &subject_b)
            .await
            .expect("the isolated answer")
            .is_empty(),
        "a subject of tenant-b is never answered through tenant-a"
    );
    assert!(
        matches!(
            stack.view.serve_impact(&tenant_a, &advisory_b).await,
            Err(ImpactReadError::TenantMismatch { .. })
        ),
        "the advisory of tenant-b does not serve through tenant-a"
    );
}

/// AC of the cycle: an error in the middle of a page fails closed, the
/// durable progress does NOT move, and the retry converges the page.
#[tokio::test(flavor = "multi_thread")]
async fn a_mid_page_apply_error_leaves_the_progress_and_the_retry_converges() {
    use hodei_evidence::RelationDeltaScan;
    use hodei_evidence_storage::DgraphDeltaLedger;

    if endpoint().is_none() {
        assert_ne!(std::env::var("HODEI_REQUIRE_IT").as_deref(), Ok("1"));
        return;
    }
    let graph_tenant = graph_profile::GraphTenant::create();
    let graph = GraphClientConfig::from_toml_str(&graph_tenant.graph_toml())
        .expect("isolated graph configuration");
    let mut client = GraphClient::connect(graph).await.expect("connect");
    client.login().await.expect("login");
    ensure_ready(&client).await.expect("schema");
    let stack = stack(Arc::new(client), "fault").await;
    let tenant = &stack.tenant;
    stack
        .frontier
        .apply_and_checkpoint(
            contains_change(tenant, &stack.advisory, "evt-first", 0),
            &delivery_of(&stack, 0, "evt-first"),
        )
        .await
        .expect("the first delivery");
    stack
        .view
        .rebuild_advisory(tenant, &stack.advisory)
        .await
        .expect("the route is materialized");
    let late = hrn_of(tenant, "Artifact", "app-1");
    stack
        .frontier
        .apply_and_checkpoint(
            contains_change(tenant, &stack.advisory, "evt-late", 1),
            &delivery_of(&stack, 1, "evt-late"),
        )
        .await
        .expect("the late delivery");
    let ledger = DgraphDeltaLedger::new(stack.frontier.clone());
    let seeded = ledger.scan(512).await.expect("the seeded deltas");
    assert!(
        seeded.len() >= 4,
        "two route-relevant deliveries seed four deltas: {}",
        seeded.len()
    );

    // The REAL adapter, failing on the SECOND apply of the page: every
    // seeded delta invalidates the route, so one page invokes the view
    // at least twice before it advances anything.
    let view = FaultyMaterializer::armed(stack.view.clone(), 2);
    let catalog: Arc<dyn AdvisoryCatalog> = Arc::new(MemoryCatalog::new([(
        stack.advisory.to_string(),
        AdvisorySeverity::Critical,
    )]));
    let facts: Arc<dyn RiskFactsReader> =
        Arc::new(DgraphRiskFacts::new(stack.view.clone(), catalog));
    let reactor =
        VulnerabilityReactor::from_ports(reactor_ports(&stack, view.clone(), facts).await);

    let failed = reactor.reconcile_impact_view().await;
    assert!(
        matches!(failed, Err(ReactorError::Unavailable(_))),
        "a mid-page apply error fails closed: {failed:?}"
    );
    // The durable progress is what an error must not move: whatever the
    // applies before the fault recomputed (an apply walks the graph's
    // CURRENT truth), the page that carried the error never committed,
    // so the checkpoint stays exactly where the pass found it.
    assert_eq!(
        stack
            .frontier
            .reconciliation_position()
            .await
            .expect("the position after the failure"),
        (0, String::new()),
        "an error in the middle of a page must NOT advance the progress"
    );

    // The fault is gone: the SAME durable cursor serves the retry, and
    // the page commits as one advance with exact convergence.
    view.disarm();
    let applied = reactor
        .reconcile_impact_view()
        .await
        .expect("the retry converges");
    assert!(
        applied >= 1,
        "the retry applied the affected routes: {applied}"
    );
    let (revision, cursor) = stack
        .frontier
        .reconciliation_position()
        .await
        .expect("the position after the retry");
    assert_eq!(revision, 1, "the whole page commits as one advance");
    assert!(!cursor.is_empty(), "the retry leaves a durable cursor");
    let rows = stack
        .view
        .rows_reaching(tenant, &late)
        .await
        .expect("the converged view");
    assert_eq!(
        rows.len(),
        1,
        "exactly one advisory reaches the subject, no duplicates: {rows:?}"
    );
    assert_eq!(rows[0].advisory, stack.advisory.to_string());
    let facts = stack
        .facts
        .risk_facts(tenant, &late)
        .await
        .expect("the facts answer");
    assert!(
        facts.established && facts.critical_reachable == 1,
        "the subject is measured after the retry: {facts:?}"
    );
}

/// AC of the cycle: TWO reactors reconciling the same page at once both
/// succeed, the page advances exactly once, and the affected routes
/// converge with exact subjects and zero duplicates.
#[tokio::test(flavor = "multi_thread")]
async fn two_reactors_reconciling_one_page_converge_exactly_once() {
    use hodei_evidence::RelationDeltaScan;
    use hodei_evidence_storage::DgraphDeltaLedger;

    if endpoint().is_none() {
        assert_ne!(std::env::var("HODEI_REQUIRE_IT").as_deref(), Ok("1"));
        return;
    }
    let graph_tenant = graph_profile::GraphTenant::create();
    let graph = GraphClientConfig::from_toml_str(&graph_tenant.graph_toml())
        .expect("isolated graph configuration");
    let mut client = GraphClient::connect(graph).await.expect("connect");
    client.login().await.expect("login");
    ensure_ready(&client).await.expect("schema");
    let stack = stack(Arc::new(client), "pace").await;
    let tenant = &stack.tenant;
    stack
        .frontier
        .apply_and_checkpoint(
            contains_change(tenant, &stack.advisory, "evt-first", 0),
            &delivery_of(&stack, 0, "evt-first"),
        )
        .await
        .expect("the first delivery");
    stack
        .view
        .rebuild_advisory(tenant, &stack.advisory)
        .await
        .expect("the route is materialized");
    let late = hrn_of(tenant, "Artifact", "app-1");
    stack
        .frontier
        .apply_and_checkpoint(
            contains_change(tenant, &stack.advisory, "evt-late", 1),
            &delivery_of(&stack, 1, "evt-late"),
        )
        .await
        .expect("the late delivery");
    let ledger = DgraphDeltaLedger::new(stack.frontier.clone());
    assert!(
        ledger.scan(512).await.expect("the seeded deltas").len() >= 4,
        "the page carries route-relevant deltas"
    );

    // A small stall on every apply keeps both contenders on the SAME
    // pre-read revision until the advance: the race is decided by the
    // server at the token, not by who started first.
    let view =
        FaultyMaterializer::stalled(stack.view.clone(), std::time::Duration::from_millis(50));
    let catalog: Arc<dyn AdvisoryCatalog> = Arc::new(MemoryCatalog::new([(
        stack.advisory.to_string(),
        AdvisorySeverity::Critical,
    )]));
    let facts_for = || {
        Arc::new(DgraphRiskFacts::new(stack.view.clone(), catalog.clone()))
            as Arc<dyn RiskFactsReader>
    };
    let left =
        VulnerabilityReactor::from_ports(reactor_ports(&stack, view.clone(), facts_for()).await);
    let right =
        VulnerabilityReactor::from_ports(reactor_ports(&stack, view.clone(), facts_for()).await);
    let (one, two) = tokio::join!(left.reconcile_impact_view(), right.reconcile_impact_view());
    one.expect("the left reconciliation");
    two.expect("the right reconciliation");
    let (revision, cursor) = stack
        .frontier
        .reconciliation_position()
        .await
        .expect("the durable position");
    assert_eq!(revision, 1, "the page advanced the checkpoint exactly once");
    assert!(!cursor.is_empty(), "the winner's cursor is the durable one");
    let rows = stack
        .view
        .rows_reaching(tenant, &late)
        .await
        .expect("the converged view");
    assert_eq!(
        rows.len(),
        1,
        "the route converged once, zero duplicate rows: {rows:?}"
    );
    assert_eq!(rows[0].advisory, stack.advisory.to_string());
    assert_eq!(rows[0].depth, 1);
    let answer = stack
        .view
        .serve_impact(tenant, &stack.advisory)
        .await
        .expect("the impact answer");
    for subject in [
        hrn_of(tenant, "Artifact", "app-0").to_string(),
        late.to_string(),
    ] {
        assert_eq!(
            answer
                .subjects
                .iter()
                .filter(|path| path.subject == subject)
                .count(),
            1,
            "the subject {subject} is answered exactly once: {:?}",
            answer.subjects
        );
    }
    let facts = stack
        .facts
        .risk_facts(tenant, &late)
        .await
        .expect("the facts answer");
    assert!(
        facts.established && facts.critical_reachable == 1,
        "the subject is measured after the race: {facts:?}"
    );
}
