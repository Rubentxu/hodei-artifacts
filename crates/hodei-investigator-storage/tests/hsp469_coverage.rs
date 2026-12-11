use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use hodei_evidence::domain::evidence::{
    EvidenceId, EvidenceRecord, EvidenceType, EvidenceVerification, Normalization, Producer,
    SourceRef,
};
use hodei_evidence::domain::graph::{GraphRelation, RelationType};
use hodei_evidence::{ContentDigest, ContentRef, ContentStore, EvidenceStore, StoreError};
use hodei_evidence_storage::InMemoryContentStore;
use hodei_investigator::freshness::{
    ChangeKind, ChangedReference, CurrentWorld, Freshness, GRAPH_SOURCE, judge,
};
use hodei_investigator::investigator::{EvidenceRetriever, ReachabilityFacts};
use hodei_investigator::read_set::ReadKind;
use hodei_investigator::report::{VerificationStatus, verify_statement};
use hodei_investigator::scope::{
    Coverage, EvidenceReadAuthorizer, FactStatus, RetrievalScope, ScopedFact,
};
use hodei_investigator_storage::{GraphSource, InvestigationRetriever};
use kernel::Hrn;

struct EmptyEvidence;
#[async_trait]
impl EvidenceStore for EmptyEvidence {
    async fn put(&self, _: EvidenceRecord) -> Result<EvidenceId, StoreError> {
        unreachable!()
    }
    async fn get(&self, _: &EvidenceId) -> Result<Option<EvidenceRecord>, StoreError> {
        Ok(None)
    }
    async fn find_by_external_id(
        &self,
        _: &Producer,
        _: &str,
    ) -> Result<Option<EvidenceRecord>, StoreError> {
        Ok(None)
    }
    async fn evidence_of_subject(
        &self,
        _: &str,
        _: &Hrn,
    ) -> Result<Vec<EvidenceRecord>, StoreError> {
        Ok(vec![])
    }
}
struct Records(Vec<EvidenceRecord>);
#[async_trait]
impl EvidenceStore for Records {
    async fn put(&self, _: EvidenceRecord) -> Result<EvidenceId, StoreError> {
        unreachable!()
    }
    async fn get(&self, _: &EvidenceId) -> Result<Option<EvidenceRecord>, StoreError> {
        Ok(None)
    }
    async fn find_by_external_id(
        &self,
        _: &Producer,
        _: &str,
    ) -> Result<Option<EvidenceRecord>, StoreError> {
        Ok(None)
    }
    async fn evidence_of_subject(
        &self,
        _: &str,
        _: &Hrn,
    ) -> Result<Vec<EvidenceRecord>, StoreError> {
        Ok(self.0.clone())
    }
}

struct Content(Option<Result<Vec<u8>, StoreError>>);
#[async_trait]
impl ContentStore for Content {
    async fn put(&self, _: Vec<u8>) -> Result<ContentDigest, StoreError> {
        unreachable!()
    }
    async fn get(&self, _: &ContentDigest) -> Result<Option<Vec<u8>>, StoreError> {
        self.0.clone().transpose()
    }
    async fn size(&self, _: &ContentDigest) -> Result<Option<u64>, StoreError> {
        Ok(Some(4))
    }
}

fn evidence(subject: &Hrn) -> EvidenceRecord {
    EvidenceRecord::builder(EvidenceId::new("shared"), subject.clone())
        .evidence_type(EvidenceType::Sbom)
        .subjects(vec![subject.clone()])
        .source(SourceRef::by_external_id("shared"))
        .content(ContentRef::by_digest(ContentDigest::of_bytes(b"data")))
        .observed_at(Utc::now())
        .recorded_at(Utc::now())
        .verification(EvidenceVerification::verified("dsse"))
        .normalization(Normalization::new("cyclonedx", "1.0.0"))
        .producer(Producer::new("connector", "test").with_version("1.0.0"))
        .build()
}

struct Graph(Vec<GraphRelation>);
#[async_trait]
impl GraphSource for Graph {
    async fn generation(&self, _: &Hrn) -> Result<u64, String> {
        Ok(42)
    }
    async fn relations_from(&self, _: &Hrn, _: &Hrn) -> Result<Vec<GraphRelation>, String> {
        Ok(self.0.clone())
    }
    async fn relations_to(&self, _: &Hrn, _: &Hrn) -> Result<Vec<GraphRelation>, String> {
        Ok(vec![])
    }
}
struct DenySecret;
#[async_trait]
impl EvidenceReadAuthorizer for DenySecret {
    async fn can_read(&self, _: &Hrn, resource: &Hrn) -> Result<(), String> {
        if resource.to_string().contains("secret") {
            Err("denied".into())
        } else {
            Ok(())
        }
    }
}
fn hrn(name: &str) -> Hrn {
    Hrn::from_string(&format!(
        "hrn:hodei:artifacts:eu-west-1:acme:Artifact/{name}"
    ))
    .unwrap()
}
fn edge(subject: &Hrn, target: &Hrn) -> GraphRelation {
    GraphRelation::new(
        RelationType::Contains,
        subject.clone(),
        target.clone(),
        subject.clone(),
        EvidenceId::new("shared"),
        Utc::now(),
    )
}
fn retriever(subject: &Hrn) -> InvestigationRetriever<Graph> {
    InvestigationRetriever::new(
        Arc::new(EmptyEvidence),
        Arc::new(InMemoryContentStore::new()),
        Graph(vec![
            edge(subject, &hrn("a")),
            edge(subject, &hrn("b")),
            edge(subject, &hrn("secret")),
        ]),
        Arc::new(DenySecret),
        subject.clone(),
    )
}
#[tokio::test]
async fn cut_and_denied_relations_do_not_enter_facts_or_manifest() {
    let subject = hrn("app");
    let mut scope = RetrievalScope::new(subject.clone(), subject.clone());
    scope.budget.max_relations = 1;
    let result = retriever(&subject).retrieve(&scope).await.unwrap();
    assert_eq!(result.coverage, Coverage::Partial { omitted: 1 });
    let serialized = format!("{:?}", result);
    assert!(!serialized.contains("secret"));
    assert!(!serialized.contains("Artifact/b"));
    assert_eq!(
        result
            .read_set
            .stamps
            .iter()
            .filter(|s| s.kind == ReadKind::Relation)
            .count(),
        1
    );
    assert!(result.read_set.stamps[0].resource.contains("Artifact/a"));
    assert_eq!(result.read_set.generations, vec![("graph".to_string(), 42)]);
}
#[tokio::test]
async fn denied_resource_count_is_not_disclosed() {
    let subject = hrn("app");
    let scope = RetrievalScope::new(subject.clone(), subject.clone());
    let make = |relations| {
        InvestigationRetriever::new(
            Arc::new(EmptyEvidence),
            Arc::new(InMemoryContentStore::new()),
            Graph(relations),
            Arc::new(DenySecret),
            subject.clone(),
        )
    };
    let one = make(vec![edge(&subject, &hrn("secret1"))]);
    let two = make(vec![
        edge(&subject, &hrn("secret1")),
        edge(&subject, &hrn("secret2")),
    ]);
    let first = one.retrieve(&scope).await.unwrap();
    let second = two.retrieve(&scope).await.unwrap();
    assert_eq!(first, second);
    assert_eq!(first.coverage, Coverage::Partial { omitted: 0 });
}

#[tokio::test]
async fn zero_depth_never_counts_out_of_scope_relations() {
    let subject = hrn("app");
    let mut scope = RetrievalScope::new(subject.clone(), subject.clone());
    scope.max_depth = 0;
    scope.budget.max_relations = 0;
    let with_relations = retriever(&subject).retrieve(&scope).await.unwrap();
    let empty = InvestigationRetriever::new(
        Arc::new(EmptyEvidence),
        Arc::new(InMemoryContentStore::new()),
        Graph(vec![]),
        Arc::new(DenySecret),
        subject.clone(),
    )
    .retrieve(&scope)
    .await
    .unwrap();
    assert_eq!(with_relations, empty);
    assert_eq!(with_relations.coverage, Coverage::Complete);
    assert!(with_relations.facts.is_empty());
    assert!(with_relations.read_set.stamps.is_empty());
}

#[tokio::test]
async fn inaccessible_content_never_resolves_a_citation_even_with_a_shared_relation_support() {
    let subject = hrn("app");
    let target = hrn("library");
    let scope = RetrievalScope::new(subject.clone(), subject.clone());
    let scenarios = [
        (None, FactStatus::Missing),
        (
            Some(Err(StoreError::Unavailable("offline".into()))),
            FactStatus::Unavailable,
        ),
        (Some(Ok(vec![0xff])), FactStatus::Undecodable),
        (Some(Ok(b"data".to_vec())), FactStatus::Loaded),
    ];
    for (response, status) in scenarios {
        let loaded = status == FactStatus::Loaded;
        let source = InvestigationRetriever::new(
            Arc::new(Records(vec![evidence(&subject)])),
            Arc::new(Content(response)),
            Graph(vec![edge(&subject, &target)]),
            Arc::new(DenySecret),
            subject.clone(),
        );
        let result = source.retrieve(&scope).await.unwrap();
        assert_eq!(
            result
                .facts
                .iter()
                .find(|fact| fact.evidence_id == "shared"
                    && fact.kind == hodei_evidence::domain::graph::NodeKind::Evidence)
                .unwrap()
                .status,
            status
        );
        assert_eq!(
            result
                .read_set
                .stamps
                .iter()
                .any(|stamp| stamp.kind == ReadKind::Evidence),
            loaded
        );
        assert_eq!(
            result
                .read_set
                .stamps
                .iter()
                .filter(|stamp| stamp.kind == ReadKind::Relation)
                .count(),
            1
        );
        let statement = format!("{subject} contains {target}");
        let expected = if loaded {
            VerificationStatus::Verified
        } else {
            VerificationStatus::Unverifiable
        };
        assert_eq!(
            verify_statement(&statement, &["shared".to_string()], &result.read_set),
            expected
        );
        if !loaded {
            assert_eq!(result.coverage, Coverage::Partial { omitted: 0 });
            // Restored metadata at the same graph generation cannot establish
            // what unavailable content was at the time of this report.
            let mut world = CurrentWorld {
                generations: vec![(GRAPH_SOURCE.into(), 42)],
                digests: vec![(
                    "shared".into(),
                    ContentDigest::of_bytes(b"data").to_string(),
                )],
                ..CurrentWorld::default()
            };
            assert!(judge(&result.read_set, &world).is_unknown());
            world.generations[0].1 = 43;
            world.changes.push(ChangedReference {
                source: GRAPH_SOURCE.into(),
                kind: ReadKind::Relation,
                resource: edge(&subject, &target).identity(),
                evidence: "shared".into(),
                what: ChangeKind::Removed,
            });
            assert!(matches!(
                judge(&result.read_set, &world),
                Freshness::Stale { .. }
            ));
        }
    }
}

struct DeepReachability;
#[async_trait]
impl ReachabilityFacts for DeepReachability {
    async fn facts_of(&self, subject: &Hrn) -> Result<Vec<ScopedFact>, String> {
        Ok(vec![ScopedFact::untrusted(
            "secret-evidence",
            "secret-content",
            vec![subject.clone(), hrn("deep")],
        )])
    }
}

#[tokio::test]
async fn out_of_scope_reachability_does_not_change_the_response() {
    let subject = hrn("app");
    let mut scope = RetrievalScope::new(subject.clone(), subject.clone());
    scope.max_depth = 0;
    let make = || {
        InvestigationRetriever::new(
            Arc::new(EmptyEvidence),
            Arc::new(InMemoryContentStore::new()),
            Graph(vec![]),
            Arc::new(DenySecret),
            subject.clone(),
        )
    };
    let baseline = make().retrieve(&scope).await.unwrap();
    let deep = make()
        .with_reachability(Arc::new(DeepReachability))
        .retrieve(&scope)
        .await
        .unwrap();
    assert_eq!(baseline, deep);
    assert_eq!(deep.coverage, Coverage::Complete);
    assert!(!format!("{deep:?}").contains("secret"));
}

#[tokio::test]
async fn node_limit_removes_the_exact_relation_even_with_shared_support() {
    let subject = hrn("app");
    let mut scope = RetrievalScope::new(subject.clone(), subject.clone());
    scope.max_nodes = 1;
    let result = retriever(&subject).retrieve(&scope).await.unwrap();
    assert_eq!(result.coverage, Coverage::Partial { omitted: 1 });
    assert_eq!(result.read_set.stamps.len(), 1);
    assert!(result.read_set.stamps[0].resource.contains("Artifact/a"));
    assert!(!format!("{:?}", result).contains("Artifact/b"));
    assert!(!format!("{:?}", result).contains("secret"));
}
