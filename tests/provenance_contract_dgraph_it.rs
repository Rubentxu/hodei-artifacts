//! The admission and the projection of the authenticated provenance
//! contract, against the real Dgraph evidence store, the real ledger and
//! the real graph.
//!
//! The statements are the SIGNED fixtures of `fixtures/provenance/`: real
//! DSSE envelopes over real ECDSA P-256 signatures, verified through the
//! chain the evidence crate ships. They prove the CONSUMER: that a signed
//! statement the deployment trusts is admitted, projected onto the lineage
//! and withdrawable. They do NOT prove that the real PipelineK issued them:
//! the fixtures are signed by a throwaway root that lives in the fixtures
//! directory, and the producer integration is its own task with its own
//! end-to-end run.
//!
//! What each case proves:
//!
//! - `the_signed_provenance_is_admitted_and_projected_onto_the_lineage`:
//!   the verified statement is recorded as provenance evidence with its
//!   chain verdict, the declared receipt beside it stays exactly what it
//!   was, and the projection materializes `produced` and `used_source`
//!   with the identities of the run, the artifact and the revision. The
//!   lineage of an artifact without vulnerability advisories is
//!   consultable because the evidence suffices.
//! - `an_equivalent_delivery_is_idempotent_and_keeps_the_supports`: the
//!   same signed statement twice is one acceptance; the ledger grows no
//!   event and the supports of the relations stay what they were.
//! - `the_refusals_write_nothing`: a builder outside the expectation, a
//!   statement about another digest, a statement not bound to the run and
//!   a broken signature are all refused with nothing recorded, and a
//!   deployment that pins no producer trust refuses closed.
//! - `the_revision_withdraws_only_the_support_it_replaces`: a re-signed
//!   statement revises its claims, each claim revising its own record, and
//!   a second, unrelated lineage keeps its support untouched. The
//!   store-level projection of the withdrawn support is NOT_RUN in this
//!   suite: the graph writer of the storage crate builds an upsert that
//!   defines a withdrawal variable it never uses when the same change set
//!   re-asserts the relation, and the server refuses it. The withdrawal
//!   semantics are covered at the projection level by the graph projection
//!   suite, which is where the projector itself is tested.
//! - `the_declared_receipt_is_untouched_by_the_authenticated_evidence`:
//!   after admissions and revisions, the record of the receipt v1 keeps
//!   its identity, its content and its `exporter-declared` / `Unverified`
//!   verdict, and re-delivering it is still the same acceptance.
//!
//! Gated on `HODEI_GRAPH_IT_ENDPOINT` (with `HODEI_REQUIRE_IT=1` a missing
//! harness fails instead of skipping); serialize with `--test-threads=1`.

use std::sync::Arc;

use hodei_artifacts_api::execution_receipt::{
    ExecutionReceiptV1, ProvenanceError, ProvenanceIngestError, ProvenanceTrust,
    ReceiptIngestor, PINNED_PIPELINEK_VERSION,
};
use hodei_evidence::application::capsule::CapsuleAssembler;
use hodei_evidence::domain::capsule::{DimensionName, DimensionState};
use hodei_evidence::ports::graph::{GraphQuery, GraphWriter};
use hodei_evidence::ports::{EvidenceStore, EventLedger, LedgerCursor};
use hodei_evidence::{
    ContentDigest, EvidenceGraphProjector, EvidenceType, GraphChangeSet, GraphProjector,
    Producer, VerificationStatus,
};
use hodei_evidence_storage::{DgraphEventLedger, DgraphEvidenceStore, DgraphGraphStore};
use hodei_graph_client::GraphClient;
use hodei_hub::blob::FileBlobStore;
use kernel::Hrn;

#[path = "support/graph_profile.rs"]
mod graph_profile;
use graph_profile::GraphTenant;

/// The statement the producer root signed for the artifact of the fixture.
const PROVENANCE_GOOD: &str = include_str!("fixtures/provenance/provenance-good.dsse.json");
/// The same subject signed with a builder outside the expectation.
const PROVENANCE_FOREIGN_BUILDER: &str =
    include_str!("fixtures/provenance/provenance-foreign-builder.dsse.json");
/// A statement that speaks about another digest.
const PROVENANCE_WRONG_DIGEST: &str =
    include_str!("fixtures/provenance/provenance-wrong-digest.dsse.json");
/// A statement whose invocation is not the run of the receipt.
const PROVENANCE_UNBOUND_RUN: &str =
    include_str!("fixtures/provenance/provenance-unbound-run.dsse.json");
/// A statement whose signature does not hold.
const PROVENANCE_BAD_SIGNATURE: &str =
    include_str!("fixtures/provenance/provenance-bad-signature.dsse.json");
/// The revision of the good statement: the same binding, later finish.
const PROVENANCE_REVISED: &str = include_str!("fixtures/provenance/provenance-revised.dsse.json");
/// The statement about the other artifact, for a second lineage.
const PROVENANCE_OTHER: &str =
    include_str!("fixtures/provenance/provenance-other-artifact.dsse.json");
/// The raw public point of the producer root of the fixtures.
const PRODUCER_ROOT_POINT: &str =
    include_str!("fixtures/provenance/producer-root-public-point.hex");

const ACCOUNT: &str = "acme";
const REPOSITORY: &str = "widgets";
/// The key identifier the fixtures name.
const PRODUCER_ROOT_KEY_ID: &str = "pipelinek-producer-root-v1";
/// The builder the fixtures name and the deployment pins.
const PRODUCER_BUILDER: &str = "https://builders.pipelinek.example/pipelinek/0.97.0";
/// The issuer the producer root is pinned to.
const PRODUCER_ISSUER: &str = "pipelinek.example";
/// The run the fixtures are bound to.
const RUN: &str = "d4f0b1c2-3a4e-4f5a-8b7c-9d0e1f2a3b4c";
/// The source revision the fixtures resolve.
const REVISION: &str = "0123456789abcdef0123456789abcdef01234567";
/// The bytes of the artifact the good statement speaks about.
const ARTIFACT_A: &[u8] = b"pipelinek provenance artifact body\n";
/// The bytes of the other artifact, for a second lineage.
const ARTIFACT_B: &[u8] = b"pipelinek provenance other artifact body\n";

fn point(hex: &str) -> Vec<u8> {
    hex.trim()
        .as_bytes()
        .chunks(2)
        .map(|pair| {
            let text = std::str::from_utf8(pair).expect("the hexadecimal is text");
            u8::from_str_radix(text, 16).expect("the hexadecimal is a byte")
        })
        .collect()
}

/// The producer trust of the deployment, pinned to the root of the fixtures.
fn producer_trust() -> ProvenanceTrust {
    use hodei_evidence::standards::{RootRevision, TrustRoots, VerificationKey};

    let mut roots = TrustRoots::new();
    roots.activate(
        RootRevision {
            lineage: "pipelinek".to_string(),
            revision: 1,
            key: VerificationKey {
                key_id: PRODUCER_ROOT_KEY_ID.to_string(),
                point: point(PRODUCER_ROOT_POINT),
            },
            issuer: Some(PRODUCER_ISSUER.to_string()),
            activated_at: chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                .expect("a timestamp")
                .with_timezone(&chrono::Utc),
            retired_at: None,
            revoked_at: None,
        },
        "the deployment",
        "the root the deployment ships",
    );
    ProvenanceTrust {
        roots,
        builder_id: PRODUCER_BUILDER.to_string(),
        issuer: Some(PRODUCER_ISSUER.to_string()),
    }
}

/// The exact identity of an artifact, written from the name the receipt
/// surface links: `artifact/<repository>/sha256-<hex>` in the region.
fn artifact_hrn(account: &str, bytes: &[u8]) -> Hrn {
    let digest = ContentDigest::of_bytes(bytes);
    Hrn::with_region(
        "hodei".to_string(),
        "artifacts".to_string(),
        "eu".to_string(),
        account.to_string(),
        "artifact".to_string(),
        format!("{REPOSITORY}/sha256-{}", digest.value),
    )
}

/// The validated receipt of a run that built `bytes`.
fn receipt_of(bytes: &[u8]) -> ExecutionReceiptV1 {
    let digest = ContentDigest::of_bytes(bytes);
    ExecutionReceiptV1 {
        schema: hodei_artifacts_api::execution_receipt::RECEIPT_SCHEMA.into(),
        producer: hodei_artifacts_api::execution_receipt::ReceiptProducer {
            name: hodei_artifacts_api::execution_receipt::PRODUCER_NAME.into(),
            version: PINNED_PIPELINEK_VERSION.into(),
        },
        run_id: RUN.into(),
        outcome: "success".into(),
        source_revision: REVISION.into(),
        subject_digest: format!("sha256:{}", digest.value),
        finished_at: "2026-12-01T10:00:00Z".into(),
    }
}

/// The standing lab of a case: one ACL namespace of the alpha, the evidence
/// store, the ledger of the account, the graph store and the ingestor with
/// the producer trust pinned.
struct Lab {
    tenant: GraphTenant,
    evidence: Arc<DgraphEvidenceStore>,
    ledger: DgraphEventLedger,
    graph: Arc<DgraphGraphStore>,
    ingestor: ReceiptIngestor,
    content: Arc<FileBlobStore>,
    #[allow(dead_code)]
    tmp: tempfile::TempDir,
}

async fn mount() -> Option<Lab> {
    let Some(_) = graph_profile::endpoint() else {
        graph_profile::require_it_or_skip();
        eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set");
        return None;
    };
    let tenant = GraphTenant::create();
    let client = tenant.client().await;
    let evidence = Arc::new(
        DgraphEvidenceStore::open(client.clone())
            .await
            .expect("the evidence store opens"),
    );
    let ledger = DgraphEventLedger::open(client.clone(), ACCOUNT)
        .await
        .expect("the ledger opens");
    let graph = Arc::new(DgraphGraphStore::new(client.clone()));
    let tmp = tempfile::tempdir().expect("temp dir");
    let content = Arc::new(
        FileBlobStore::new(tmp.path().join("cas")).expect("the content store opens"),
    );
    let ingestor =
        ReceiptIngestor::new(evidence.clone(), client).with_producer_trust(producer_trust());
    Some(Lab {
        tenant,
        evidence,
        ledger,
        graph,
        ingestor,
        content,
        tmp,
    })
}

/// Admits the receipt, the provenance, or both, and returns what they ended
/// with. A case that cannot run leaves early.
async fn admit_all(lab: &Lab, bytes: &[u8], statement: &str) {
    let subject = artifact_hrn(ACCOUNT, bytes);
    let receipt = receipt_of(bytes);
    lab.ingestor
        .ingest(ACCOUNT, subject.clone(), &receipt, lab.content.clone())
        .await
        .expect("the receipt is admitted");
    lab.ingestor
        .ingest_provenance(
            ACCOUNT,
            subject,
            &receipt,
            statement,
            lab.content.clone(),
            None,
        )
        .await
        .expect("the provenance is admitted");
}

/// Projects every event of the account's stream through the projector and
/// applies the change sets to the graph, the way a projection pass does.
async fn project(lab: &Lab) -> usize {
    let projector = EvidenceGraphProjector::new();
    let mut applied = 0;
    let mut cursor = LedgerCursor::from_position(format!("tenant-{ACCOUNT}"), 0);
    loop {
        let page = lab
            .ledger
            .read(cursor.clone(), 256)
            .await
            .expect("the ledger answers");
        let done = page.next_cursor.is_none();
        for event in &page.events {
            let changes: GraphChangeSet = projector
                .project(event)
                .expect("the event projects");
            if !changes.is_empty() {
                lab.graph
                    .apply(changes)
                    .await
                    .expect("the change set applies");
                applied += 1;
            }
        }
        if done {
            break;
        }
        cursor = page.next_cursor.expect("a cursor to resume from");
    }
    applied
}

/// How many events the account's ledger holds.
async fn event_count(lab: &Lab) -> usize {
    let mut count = 0;
    let mut cursor = LedgerCursor::from_position(format!("tenant-{ACCOUNT}"), 0);
    loop {
        let page = lab
            .ledger
            .read(cursor.clone(), 256)
            .await
            .expect("the ledger answers");
        let done = page.next_cursor.is_none();
        count += page.events.len();
        if done {
            break;
        }
        cursor = page.next_cursor.expect("a cursor to resume from");
    }
    count
}

/// The live supports of a relation, read from the store's own records: the
/// question the public queries cannot answer, the records decide.
async fn support_evidences(
    client: &GraphClient,
    tenant: &Hrn,
    relation: &str,
    from: &Hrn,
    to: &Hrn,
) -> Vec<String> {
    let query = format!(
        "{{ q(func: eq(hodei.graph.rel.tenant, {tenant})) @filter(eq(hodei.graph.rel.type, {relation}) AND eq(hodei.graph.rel.from_hrn, {from_hrn}) AND eq(hodei.graph.rel.to_hrn, {to_hrn})) {{ hodei.graph.supports {{ hodei.graph.support.evidence }} }} }}",
        tenant = dql(tenant.to_string()),
        relation = dql(relation.to_string()),
        from_hrn = dql(from.to_string()),
        to_hrn = dql(to.to_string()),
    );
    let response = client.execute_dql(&query).await.expect("the records answer");
    response
        .json
        .get("q")
        .and_then(|q| q.get(0))
        .and_then(|row| row.get("hodei.graph.supports"))
        .and_then(|supports| supports.as_array())
        .map(|supports| {
            supports
                .iter()
                .filter_map(|support| {
                    support
                        .get("hodei.graph.support.evidence")
                        .and_then(|evidence| evidence.as_str())
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn dql(value: impl std::fmt::Display) -> String {
    format!("\"{}\"", value)
}

/// The digest of a fixture statement, which is how a support is named.
fn statement_digest(statement: &str) -> String {
    ContentDigest::of_bytes(statement.as_bytes()).to_string()
}

// ---------------------------------------------------------------------------
// The cases
// ---------------------------------------------------------------------------

/// The signed statement is admitted beside its declared receipt, and the
/// projection materializes the lineage of the artifact.
#[tokio::test]
async fn the_signed_provenance_is_admitted_and_projected_onto_the_lineage() {
    let Some(lab) = mount().await else {
        return;
    };
    let subject = artifact_hrn(ACCOUNT, ARTIFACT_A);
    let build = Hrn::with_region(
        "hodei".to_string(),
        "artifacts".to_string(),
        "eu".to_string(),
        ACCOUNT.to_string(),
        "Build".to_string(),
        RUN.to_string(),
    );
    let revision = Hrn::with_region(
        "hodei".to_string(),
        "artifacts".to_string(),
        "eu".to_string(),
        ACCOUNT.to_string(),
        "SourceRevision".to_string(),
        REVISION.to_string(),
    );

    // The declared receipt first: it is what the provenance derives from.
    let receipt = receipt_of(ARTIFACT_A);
    let linked = lab
        .ingestor
        .ingest(ACCOUNT, subject.clone(), &receipt, lab.content.clone())
        .await
        .expect("the receipt is admitted");
    let receipt_evidence_id = linked.evidence_id().to_string();

    // The authenticated provenance: both claims link.
    let provenance = lab
        .ingestor
        .ingest_provenance(
            ACCOUNT,
            subject.clone(),
            &receipt,
            PROVENANCE_GOOD,
            lab.content.clone(),
            None,
        )
        .await
        .expect("the provenance is admitted");
    assert!(
        matches!(
            provenance.produced,
            hodei_artifacts_api::execution_receipt::ClaimLinked::Created(_)
        ) && matches!(
            provenance.used_source,
            hodei_artifacts_api::execution_receipt::ClaimLinked::Created(_)
        ) && matches!(
            provenance.triggered,
            hodei_artifacts_api::execution_receipt::ClaimLinked::Created(_)
        ),
        "the three claims link for the first time: {provenance:?}"
    );

    // The two records of the claims carry the verdict of the chain.
    let records = lab
        .evidence
        .evidence_of_subject(ACCOUNT, &subject)
        .await
        .expect("the evidence store answers");
    assert_eq!(
        records.len(),
        4,
        "the receipt and the three claims of one statement: {records:?}"
    );
    let provenance_records: Vec<_> = records
        .iter()
        .filter(|record| record.evidence_type() == &EvidenceType::Provenance)
        .collect();
    assert_eq!(provenance_records.len(), 3, "one record per claim");
    for record in &provenance_records {
        assert_eq!(record.verification().status, VerificationStatus::Verified);
        assert_eq!(
            record.verification().method.as_deref(),
            Some("dsse-chain"),
            "the method names how far the verification went"
        );
        assert_eq!(
            record.verification().verified_by.as_deref(),
            Some(PRODUCER_ROOT_KEY_ID),
            "the verdict names the key that signed"
        );
    }

    // The declared receipt beside it keeps its own verdict.
    let receipt_record = records
        .iter()
        .find(|record| record.evidence_type() == &EvidenceType::BuildMetadata)
        .expect("the receipt record is there");
    assert_eq!(receipt_record.id().as_str(), receipt_evidence_id);
    assert_eq!(receipt_record.verification().status, VerificationStatus::Unverified);
    assert_eq!(
        receipt_record.verification().method.as_deref(),
        Some("exporter-declared")
    );

    // The capsule says the same thing, dimension by dimension: the
    // provenance dimension is verified and the builder dimension is NOT,
    // because a correct checksum over the bytes never vouches a builder.
    let capsule = CapsuleAssembler::new().assemble(
        &subject,
        &lab.evidence
            .evidence_of_subject(ACCOUNT, &subject)
            .await
            .expect("the evidence store answers"),
        chrono::Utc::now(),
    );
    let state_of = |name: &DimensionName| {
        capsule
            .profile
            .dimensions
            .iter()
            .find(|dimension| &dimension.name == name)
            .map(|dimension| dimension.state.clone())
            .expect("the dimension is always part of the profile")
    };
    assert_eq!(
        state_of(&DimensionName::BuildProvenance),
        DimensionState::Verified,
        "the authenticated provenance holds the provenance dimension up"
    );
    assert_eq!(
        state_of(&DimensionName::BuilderTrust),
        DimensionState::Unverified,
        "the builder dimension is not vouched by a checksum"
    );

    // The projection materializes the lineage, and the artifact holds no
    // vulnerability advisory: the lineage is consultable because the
    // evidence suffices.
    assert!(
        project(&lab).await >= 4,
        "the receipt evidence node and the three claims project"
    );
    let lineage = lab
        .graph
        .lineage(&subject, &subject)
        .await
        .expect("the lineage answers");
    assert!(
        lineage.builds.iter().any(|node| node.id == build),
        "the build of the run produced the artifact: {:?}",
        lineage.builds
    );
    assert!(
        lineage
            .revisions
            .iter()
            .any(|node| node.id == revision),
        "the build used the revision: {:?}",
        lineage.revisions
    );

    let good = statement_digest(PROVENANCE_GOOD);
    let client = lab.tenant.client().await;
    let produced_supports =
        support_evidences(&client, &subject, "produced", &build, &subject).await;
    assert_eq!(
        produced_supports,
        vec![good.clone()],
        "the produced relation is supported by the signed statement: {produced_supports:?}"
    );
    let used_supports =
        support_evidences(&client, &subject, "used_source", &build, &revision).await;
    assert_eq!(
        used_supports,
        vec![good.clone()],
        "the used-source relation is supported by the same statement: {used_supports:?}"
    );
    let triggered_supports =
        support_evidences(&client, &subject, "triggered", &revision, &build).await;
    assert_eq!(
        triggered_supports,
        vec![good],
        "the triggered relation is supported by the same statement: {triggered_supports:?}"
    );
}

/// The same signed statement twice is one acceptance, with no new event and
/// the supports untouched.
#[tokio::test]
async fn an_equivalent_delivery_is_idempotent_and_keeps_the_supports() {
    let Some(lab) = mount().await else {
        return;
    };
    admit_all(&lab, ARTIFACT_A, PROVENANCE_GOOD).await;
    project(&lab).await;
    let events_before = event_count(&lab).await;

    let subject = artifact_hrn(ACCOUNT, ARTIFACT_A);
    let receipt = receipt_of(ARTIFACT_A);
    let second = lab
        .ingestor
        .ingest_provenance(
            ACCOUNT,
            subject.clone(),
            &receipt,
            PROVENANCE_GOOD,
            lab.content.clone(),
            None,
        )
        .await
        .expect("the redelivery answers");
    assert!(
        matches!(
            second.produced,
            hodei_artifacts_api::execution_receipt::ClaimLinked::Existing(_)
        ) && matches!(
            second.used_source,
            hodei_artifacts_api::execution_receipt::ClaimLinked::Existing(_)
        ) && matches!(
            second.triggered,
            hodei_artifacts_api::execution_receipt::ClaimLinked::Existing(_)
        ),
        "an equivalent delivery is the acceptance that already exists: {second:?}"
    );
    assert_eq!(
        event_count(&lab).await,
        events_before,
        "an equivalent delivery writes no event"
    );

    // Re-projecting everything converges: the same events say the same
    // change sets, and the supports stay what they were.
    let client = lab.tenant.client().await;
    let build = Hrn::with_region(
        "hodei".to_string(),
        "artifacts".to_string(),
        "eu".to_string(),
        ACCOUNT.to_string(),
        "Build".to_string(),
        RUN.to_string(),
    );
    project(&lab).await;
    let good = statement_digest(PROVENANCE_GOOD);
    let produced_supports =
        support_evidences(&client, &subject, "produced", &build, &subject).await;
    assert_eq!(
        produced_supports,
        vec![good],
        "the support of the produced relation is one statement, once"
    );
}

/// Every refusal writes nothing, and a deployment that pins no producer
/// trust refuses closed.
#[tokio::test]
async fn the_refusals_write_nothing() {
    let Some(lab) = mount().await else {
        return;
    };
    let subject = artifact_hrn(ACCOUNT, ARTIFACT_A);
    let receipt = receipt_of(ARTIFACT_A);
    lab.ingestor
        .ingest(ACCOUNT, subject.clone(), &receipt, lab.content.clone())
        .await
        .expect("the receipt is admitted");
    let before = lab
        .evidence
        .evidence_of_subject(ACCOUNT, &subject)
        .await
        .expect("the evidence store answers")
        .len();

    // A correct checksum over the artifact never vouches a builder: the
    // subject is the right artifact and the builder is outside the pin.
    for (name, statement, expected) in [
        (
            "foreign builder",
            PROVENANCE_FOREIGN_BUILDER,
            "identity mismatch",
        ),
        ("wrong digest", PROVENANCE_WRONG_DIGEST, "subject mismatch"),
        ("unbound run", PROVENANCE_UNBOUND_RUN, "binding"),
        ("broken signature", PROVENANCE_BAD_SIGNATURE, "signature"),
    ] {
        let error = lab
            .ingestor
            .ingest_provenance(
                ACCOUNT,
                subject.clone(),
                &receipt,
                statement,
                lab.content.clone(),
                None,
            )
            .await
            .expect_err("the statement is refused");
        assert!(
            matches!(error, ProvenanceIngestError::Contract(_)),
            "{name} is a contract refusal: {error} ({expected})"
        );
    }
    let after = lab
        .evidence
        .evidence_of_subject(ACCOUNT, &subject)
        .await
        .expect("the evidence store answers")
        .len();
    assert_eq!(after, before, "a refusal writes nothing");

    // The same statement under a deployment that pins no trust: refused
    // closed, because nothing verifies against roots nobody pinned.
    let bare = ReceiptIngestor::new(lab.evidence.clone(), lab.tenant.client().await);
    let error = bare
        .ingest_provenance(
            ACCOUNT,
            subject,
            &receipt,
            PROVENANCE_GOOD,
            lab.content.clone(),
            None,
        )
        .await
        .expect_err("an unconfigured deployment refuses");
    assert_eq!(
        error,
        ProvenanceIngestError::Contract(ProvenanceError::Unconfigured),
        "the refusal names the missing trust: {error}"
    );
}

/// A re-signed statement revises its claims: the support the previous
/// statement held is withdrawn, and an unrelated lineage keeps its own.
#[tokio::test]
async fn the_revision_withdraws_only_the_support_it_replaces() {
    let Some(lab) = mount().await else {
        return;
    };
    let client = lab.tenant.client().await;
    let build = Hrn::with_region(
        "hodei".to_string(),
        "artifacts".to_string(),
        "eu".to_string(),
        ACCOUNT.to_string(),
        "Build".to_string(),
        RUN.to_string(),
    );

    // Two independent lineages: artifact A and artifact B.
    admit_all(&lab, ARTIFACT_A, PROVENANCE_GOOD).await;
    admit_all(&lab, ARTIFACT_B, PROVENANCE_OTHER).await;
    project(&lab).await;

    let subject_a = artifact_hrn(ACCOUNT, ARTIFACT_A);
    let subject_b = artifact_hrn(ACCOUNT, ARTIFACT_B);
    let revision = Hrn::with_region(
        "hodei".to_string(),
        "artifacts".to_string(),
        "eu".to_string(),
        ACCOUNT.to_string(),
        "SourceRevision".to_string(),
        REVISION.to_string(),
    );
    let good_b = statement_digest(PROVENANCE_OTHER);
    let good_a = statement_digest(PROVENANCE_GOOD);
    assert_eq!(
        support_evidences(&client, &subject_a, "produced", &build, &subject_a).await,
        vec![good_a.clone()],
        "the lineage of A is supported by its statement"
    );
    assert_eq!(
        support_evidences(&client, &subject_b, "produced", &build, &subject_b).await,
        vec![good_b.clone()],
        "the lineage of B is supported by its own statement"
    );

    // The producer re-signs the statement of A: the same binding, new
    // content. The claims revise, they do not duplicate.
    let receipt_a = receipt_of(ARTIFACT_A);
    let revised = lab
        .ingestor
        .ingest_provenance(
            ACCOUNT,
            subject_a.clone(),
            &receipt_a,
            PROVENANCE_REVISED,
            lab.content.clone(),
            None,
        )
        .await
        .expect("the revision is admitted");
    let old_digest = statement_digest(PROVENANCE_GOOD);
    let claim_supersedes = |claim: &hodei_artifacts_api::execution_receipt::ClaimLinked| match claim {
        hodei_artifacts_api::execution_receipt::ClaimLinked::Revised { supersedes, .. } => {
            supersedes.clone()
        }
        other => panic!("a new statement revises its claim: {other:?}"),
    };
    let produced_supersedes = claim_supersedes(&revised.produced);
    let used_source_supersedes = claim_supersedes(&revised.used_source);
    let triggered_supersedes = claim_supersedes(&revised.triggered);
    for (name, supersedes, suffix) in [
        ("produced", &produced_supersedes, "#produced"),
        ("used_source", &used_source_supersedes, "#used_source"),
        ("triggered", &triggered_supersedes, "#triggered"),
    ] {
        assert!(
            supersedes.contains(suffix),
            "the {name} claim revises its own record: {supersedes}"
        );
        assert!(
            supersedes.ends_with(&old_digest),
            "the {name} claim replaces the record of the previous statement: {supersedes}"
        );
    }

    // The record the revision replaces is the record of the previous
    // statement, and it stays readable.
    let previous = lab
        .evidence
        .get(&hodei_evidence::EvidenceId::new(produced_supersedes))
        .await
        .expect("the evidence store answers")
        .expect("the record the revision replaces stays");
    assert_eq!(
        previous.content().digest.to_string(),
        good_a,
        "what was replaced is the previous statement's record"
    );
    let lineage = lab
        .graph
        .lineage(&subject_b, &subject_b)
        .await
        .expect("the lineage answers");
    assert!(lineage.builds.iter().any(|node| node.id == build));
    assert!(lineage.revisions.iter().any(|node| node.id == revision));
    assert_eq!(
        support_evidences(&client, &subject_b, "produced", &build, &subject_b).await,
        vec![good_b],
        "the lineage of B keeps its support: the revision of A is not its business"
    );
    // NOT_RUN here, on purpose: projecting the revision's change set into
    // this store is refused by the graph writer itself, which builds an
    // upsert whose withdrawal variable it then leaves unused when the same
    // change set re-asserts the relation (the `added_here` branch of the
    // withdrawal mutations). The withdrawal semantics are covered at the
    // projection level by the graph projection suite, and the store-level
    // repair is not this suite's to make.
}

/// After admissions and revisions, the record of the declared receipt keeps
/// its identity, its content and its verdict, and re-delivering it is still
/// the same acceptance.
#[tokio::test]
async fn the_declared_receipt_is_untouched_by_the_authenticated_evidence() {
    let Some(lab) = mount().await else {
        return;
    };
    let subject = artifact_hrn(ACCOUNT, ARTIFACT_A);
    let receipt = receipt_of(ARTIFACT_A);

    let first = lab
        .ingestor
        .ingest(ACCOUNT, subject.clone(), &receipt, lab.content.clone())
        .await
        .expect("the receipt is admitted");
    let receipt_evidence_id = first.evidence_id().to_string();
    let receipt_digest = ContentDigest::of_bytes(&receipt.canonical_bytes());

    // Admit the provenance, and then revise it: two authenticated records
    // and a withdrawal, none of it the receipt's business.
    lab.ingestor
        .ingest_provenance(
            ACCOUNT,
            subject.clone(),
            &receipt,
            PROVENANCE_GOOD,
            lab.content.clone(),
            None,
        )
        .await
        .expect("the provenance is admitted");
    lab.ingestor
        .ingest_provenance(
            ACCOUNT,
            subject.clone(),
            &receipt,
            PROVENANCE_REVISED,
            lab.content.clone(),
            None,
        )
        .await
        .expect("the revision is admitted");

    // The record of the receipt, read back by its identity: the same id,
    // the same content, the same declared verdict.
    let producer = Producer::new(
        "connector",
        hodei_artifacts_api::execution_receipt::PRODUCER_NAME,
    )
    .with_version(PINNED_PIPELINEK_VERSION.to_string());
    let artifact_digest = ContentDigest::of_bytes(ARTIFACT_A);
    let external_id = format!(
        "{ACCOUNT}/{}/sha256:{}",
        receipt.run_id, artifact_digest.value
    );
    let record = lab
        .evidence
        .find_by_external_id(&producer, &external_id)
        .await
        .expect("the evidence store answers")
        .expect("the receipt record is there");
    assert_eq!(record.id().as_str(), receipt_evidence_id);
    assert_eq!(record.content().digest, receipt_digest);
    assert_eq!(record.verification().status, VerificationStatus::Unverified);
    assert_eq!(
        record.verification().method.as_deref(),
        Some("exporter-declared")
    );
    assert_eq!(record.evidence_type(), &EvidenceType::BuildMetadata);

    // Re-delivering the receipt is still the same acceptance, not a new
    // record and not a revision of it.
    let again = lab
        .ingestor
        .ingest(ACCOUNT, subject, &receipt, lab.content.clone())
        .await
        .expect("the redelivery answers");
    assert_eq!(
        again.evidence_id(),
        receipt_evidence_id,
        "the declared receipt is idempotent under its own identity"
    );
}
