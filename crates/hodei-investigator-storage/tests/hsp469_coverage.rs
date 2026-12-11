use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use hodei_evidence::domain::evidence::{EvidenceId, EvidenceRecord, Producer};
use hodei_evidence::domain::graph::{GraphRelation, RelationType};
use hodei_evidence::{EvidenceStore, StoreError};
use hodei_evidence_storage::InMemoryContentStore;
use hodei_investigator::investigator::EvidenceRetriever;
use hodei_investigator::read_set::ReadKind;
use hodei_investigator::scope::{Coverage, EvidenceReadAuthorizer, RetrievalScope};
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
