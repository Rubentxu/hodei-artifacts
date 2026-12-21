use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use chrono::Utc;
use hodei_evidence::domain::evidence::{EvidenceId, EvidenceRecord, Producer};
use hodei_evidence::domain::graph::{GraphRelation, RelationType};
use hodei_evidence::{EvidenceStore, StoreError};
use hodei_evidence_storage::InMemoryContentStore;
use hodei_investigator::investigator::EvidenceRetriever;
use hodei_investigator::read_set::{ReadKind, ReadSet, ReadStamp};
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

struct AllowAll;
#[async_trait]
impl EvidenceReadAuthorizer for AllowAll {
    async fn can_read(&self, _: &Hrn, _: &Hrn) -> Result<(), String> {
        Ok(())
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

struct FixedGraph(Vec<GraphRelation>);
#[async_trait]
impl GraphSource for FixedGraph {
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

struct SequencedGraph {
    relations: Vec<GraphRelation>,
    generation_calls: AtomicUsize,
}
#[async_trait]
impl GraphSource for SequencedGraph {
    async fn generation(&self, _: &Hrn) -> Result<u64, String> {
        let call = self.generation_calls.fetch_add(1, Ordering::SeqCst);
        Ok(42 + u64::try_from(call).unwrap_or(u64::MAX))
    }
    async fn relations_from(&self, _: &Hrn, _: &Hrn) -> Result<Vec<GraphRelation>, String> {
        Ok(self.relations.clone())
    }
    async fn relations_to(&self, _: &Hrn, _: &Hrn) -> Result<Vec<GraphRelation>, String> {
        Ok(vec![])
    }
}

fn hrn(name: &str) -> Hrn {
    Hrn::from_string(&format!(
        "hrn:hodei:artifacts:eu-west-1:acme:Artifact/{name}"
    ))
    .unwrap()
}

fn edge(subject: &Hrn, target: Hrn, evidence: &str) -> GraphRelation {
    GraphRelation::new(
        RelationType::Contains,
        subject.clone(),
        target,
        subject.clone(),
        EvidenceId::new(evidence),
        Utc::now(),
    )
}

fn retriever_with<G: GraphSource + Send + Sync + 'static>(
    graph: G,
    authorizer: Arc<dyn EvidenceReadAuthorizer>,
    tenant: Hrn,
) -> InvestigationRetriever<G> {
    InvestigationRetriever::new(
        Arc::new(EmptyEvidence),
        Arc::new(InMemoryContentStore::new()),
        graph,
        authorizer,
        tenant,
    )
}

#[tokio::test]
async fn a_space_in_the_presentation_does_not_drop_the_relation_stamp() {
    let subject = hrn("app");
    // The presentation of this relation has four whitespace-separated
    // words, because the target HRN carries a space in its resource id.
    // The stamp is the typed identity, so the read-set must keep it
    // whatever the presentation looks like.
    let spaced_target = Hrn::with_region(
        "hodei".to_string(),
        "artifacts".to_string(),
        "eu-west-1".to_string(),
        "acme".to_string(),
        "Artifact".to_string(),
        "lib x".to_string(),
    );
    let relation = edge(&subject, spaced_target, "shared");
    let identity = relation.identity();
    let source = retriever_with(
        FixedGraph(vec![relation]),
        Arc::new(AllowAll),
        subject.clone(),
    );
    let scope = RetrievalScope::new(subject.clone(), subject.clone());
    let result = source.retrieve(&scope).await.unwrap();

    assert_eq!(result.facts.len(), 1);
    assert!(
        result.facts[0].text.contains("lib x"),
        "the presentation still carries the spaced target: {}",
        result.facts[0].text
    );
    let mut expected = ReadSet::empty();
    expected.generation("graph", 42);
    expected.read(ReadStamp::relation(&identity, "shared"));
    assert_eq!(
        result.read_set.stamps, expected.stamps,
        "the relation stamp survives a presentation with a space"
    );
    assert_eq!(result.read_set.fingerprint(), expected.fingerprint());
}

#[tokio::test]
async fn only_visible_relation_stamps_survive_the_cut() {
    let subject = hrn("app");
    let kept_relation = edge(&subject, hrn("a"), "shared");
    let source = retriever_with(
        FixedGraph(vec![
            kept_relation.clone(),
            edge(&subject, hrn("b"), "shared"),
            edge(&subject, hrn("secret"), "shared"),
        ]),
        Arc::new(DenySecret),
        subject.clone(),
    );
    let mut scope = RetrievalScope::new(subject.clone(), subject.clone());
    scope.max_nodes = 1;
    let result = source.retrieve(&scope).await.unwrap();

    assert_eq!(result.coverage, Coverage::Partial { omitted: 1 });
    assert_eq!(
        result
            .read_set
            .stamps
            .iter()
            .filter(|stamp| stamp.kind == ReadKind::Relation)
            .cloned()
            .collect::<Vec<_>>(),
        vec![ReadStamp::relation(kept_relation.identity(), "shared")],
        "only the visible relation is sealed"
    );
    let serialized = format!("{:?}", result);
    assert!(!serialized.contains("Artifact/b"));
    assert!(!serialized.contains("secret"));
}

#[tokio::test]
async fn a_generation_change_during_the_read_is_stale() {
    let subject = hrn("app");
    let source = retriever_with(
        SequencedGraph {
            relations: vec![edge(&subject, hrn("a"), "shared")],
            generation_calls: AtomicUsize::new(0),
        },
        Arc::new(AllowAll),
        subject.clone(),
    );
    let scope = RetrievalScope::new(subject.clone(), subject.clone());
    let error = source.retrieve(&scope).await.unwrap_err();

    assert_eq!(
        error,
        hodei_investigator::scope::RetrievalError::Stale {
            source: "graph".to_string(),
            expected: 42,
            found: 43,
        }
    );
}

#[tokio::test]
async fn a_thousand_relations_seal_every_visible_identity() {
    let subject = hrn("app");
    let relations: Vec<GraphRelation> = (0..1000)
        .map(|index| {
            edge(
                &subject,
                hrn(&format!("lib-{index}")),
                &format!("ev-{index}"),
            )
        })
        .collect();
    let source = retriever_with(FixedGraph(relations), Arc::new(AllowAll), subject.clone());
    let mut scope = RetrievalScope::new(subject.clone(), subject.clone());
    scope.max_nodes = 2000;
    scope.budget.max_relations = 2000;
    let result = source.retrieve(&scope).await.unwrap();

    assert_eq!(result.facts.len(), 1000);
    assert_eq!(result.coverage, Coverage::Complete);
    let relation_stamps = result
        .read_set
        .stamps
        .iter()
        .filter(|stamp| stamp.kind == ReadKind::Relation)
        .count();
    assert_eq!(relation_stamps, 1000);
}

#[tokio::test]
async fn the_relation_budget_truncates_and_declares_the_omission() {
    let subject = hrn("app");
    let relations: Vec<GraphRelation> = (0..25)
        .map(|index| {
            edge(
                &subject,
                hrn(&format!("lib-{index}")),
                &format!("ev-{index}"),
            )
        })
        .collect();
    let mut identities: Vec<String> = relations
        .iter()
        .map(|relation| relation.identity())
        .collect();
    identities.sort_by_key(|identity| format!("{identity:?}"));
    let source = retriever_with(FixedGraph(relations), Arc::new(AllowAll), subject.clone());
    let mut scope = RetrievalScope::new(subject.clone(), subject.clone());
    scope.budget.max_relations = 10;
    let result = source.retrieve(&scope).await.unwrap();

    assert_eq!(result.coverage, Coverage::Partial { omitted: 15 });
    let mut sealed: Vec<String> = result
        .read_set
        .stamps
        .iter()
        .filter(|stamp| stamp.kind == ReadKind::Relation)
        .map(|stamp| stamp.resource.clone())
        .collect();
    sealed.sort();
    let mut expected = identities[..10].to_vec();
    expected.sort();
    assert_eq!(sealed, expected, "only the kept relations are sealed");
}
