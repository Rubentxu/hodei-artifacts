//! HSP-583: a digest retention placed between the mark and the resumption
//! must not lose the content.
//!
//! Over the real Dgraph engine (gated on `HODEI_GRAPH_IT_ENDPOINT` like the
//! other stack ITs; serialized with `--test-threads=1`). Two clients over
//! the same alpha stand in for two replicas: replica A claims and durably
//! marks an orphan, its lease dies, replica B places a direct retention by
//! digest and resumes the paused mark. What is proven:
//!
//! - **AC1** the resumed pass does not delete retained content and records
//!   no withdrawal intent over it; the bytes stay readable.
//! - **AC2** the inverse order (retention before any mark) retains; an
//!   already-expired retention (controlled clock through `expires_at` in
//!   the past) does not retain; releasing the retention after the mark
//!   lets the resume sweep.
//! - **AC3** retention and withdrawal intent never both land for a digest:
//!   sequentially in both orders and concurrently from two writers. The
//!   conditional delete on the marked version (republication control) is
//!   untouched by this change.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use hodei_artifacts_api::gc::{CoordinatedPass, GcService, PassAction, PassConfig};
use hodei_catalog::{
    AllowAllAuthorizer, CatalogError, ContentHold, ContentLedger, DeletionState, GcDeletion, GcRun,
    HoldScope, RunCandidate, RunState,
};
use hodei_catalog_storage::DgraphCatalogStore;
use hodei_evidence::ContentDigest;
use hodei_graph_client::{GraphClient, GraphClientConfig};
use hodei_hub::blob::{BlobStore, FileBlobStore};

fn uat_root() -> std::path::PathBuf {
    let workspace = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = std::env::var_os("HODEI_UAT_ROOT")
        .map(|path| workspace.join(path))
        .unwrap_or_else(|| workspace.join("target/uat"));
    std::fs::create_dir_all(root.join("hsp583")).expect("the UAT evidence directory");
    root.join("hsp583")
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

async fn fresh_client() -> Option<Arc<GraphClient>> {
    let Some(config) = config_from_env() else {
        assert!(
            std::env::var("HODEI_REQUIRE_IT").as_deref() != Ok("1"),
            "HODEI_REQUIRE_IT=1 but HODEI_GRAPH_IT_ENDPOINT is not set: a skipped IT is a false green"
        );
        eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set");
        return None;
    };
    let mut client = GraphClient::connect(config).await.expect("Dgraph connects");
    client.login().await.expect("Dgraph ACL login succeeds");
    Some(Arc::new(client))
}

fn nonce() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos()
        .to_string()
}

fn account(tag: &str) -> String {
    format!("it583{}{}", tag, &nonce()[8..])
}

async fn open_store(client: Arc<GraphClient>) -> Arc<DgraphCatalogStore> {
    let mut last = String::new();
    for attempt in 0..8u64 {
        match DgraphCatalogStore::open(client.clone(), Arc::new(AllowAllAuthorizer)).await {
            Ok(store) => return Arc::new(store),
            Err(error) => {
                last = error.to_string();
                tokio::time::sleep(Duration::from_millis(250 * (attempt + 1))).await;
            }
        }
    }
    panic!("the catalog store opens: {last}");
}

fn ledger(store: &Arc<DgraphCatalogStore>) -> Arc<dyn ContentLedger> {
    Arc::clone(store) as Arc<dyn ContentLedger>
}

fn a_run(scope: &str, run_id: &str, generation: u64, candidates: Vec<RunCandidate>) -> GcRun {
    GcRun {
        id: run_id.to_string(),
        state: RunState::Marked,
        grace_secs: 0,
        actor: scope.to_string(),
        candidates,
        marked_at: Utc::now(),
        deleted: 0,
        bytes_freed: 0,
        swept_at: None,
        scope: Some(scope.to_string()),
        generation: Some(generation),
    }
}

fn digest_hold(
    id: &str,
    digest: &ContentDigest,
    expires_at: Option<chrono::DateTime<Utc>>,
) -> ContentHold {
    ContentHold {
        id: id.to_string(),
        scope: HoldScope::Digest {
            digest: digest.clone(),
        },
        reason: "hsp583 retention race".to_string(),
        actor: "ops".to_string(),
        created_at: Utc::now(),
        expires_at,
    }
}

fn an_intent(digest: &ContentDigest, scope: &str, run_id: &str) -> GcDeletion {
    GcDeletion {
        digest: digest.clone(),
        length: 12,
        run_id: run_id.to_string(),
        actor: "worker".to_string(),
        account: scope.to_string(),
        state: DeletionState::Intended,
        at: Utc::now(),
        marker: Some(format!("mtime:test:{}", digest.value)),
    }
}

/// AC1: mark on replica A, pause (the short lease dies), direct retention
/// by digest from replica B, resume with replica B. The content stays
/// readable and no intent is recorded over it.
#[tokio::test]
async fn a_digest_hold_after_the_mark_survives_the_resume_by_another_replica() {
    let Some(client_a) = fresh_client().await else {
        return;
    };
    let client_b = fresh_client().await.expect("the second replica connects");
    let store_a = open_store(client_a).await;
    let store_b = open_store(client_b).await;
    let scope = account("ac1");

    let cas_root = uat_root().join(format!("cas-{scope}"));
    std::fs::create_dir_all(&cas_root).expect("the CAS directory");
    let content = Arc::new(FileBlobStore::new(&cas_root).expect("the file CAS"));
    // Unique per execution: the alpha is shared and a retention placed
    // by an earlier run of this very test must not count as live here.
    let held_bytes = format!("held-after-mark-{}", nonce());
    let orphan = content
        .put(held_bytes.as_bytes())
        .await
        .expect("the orphan blob");

    // Replica A claims with a short lease and marks durably, then dies.
    let lease_a = ledger(&store_a)
        .claim_gc_pass(&scope, "worker-a", Duration::from_secs(2), Utc::now())
        .await
        .expect("claim A");
    let run_id = format!("gc-ac1-{}", &nonce()[8..]);
    ledger(&store_a)
        .mark_run_fenced(
            &scope,
            &lease_a,
            &a_run(
                &scope,
                &run_id,
                lease_a.generation,
                vec![RunCandidate {
                    digest: orphan.clone(),
                    length: held_bytes.len() as u64,
                }],
            ),
            std::slice::from_ref(&orphan),
        )
        .await
        .expect("the durable mark lands");
    tokio::time::sleep(Duration::from_millis(2_500)).await;

    // Replica B places the retention while the mark is paused.
    let hold = digest_hold(
        &format!("hold-ac1-{}", &nonce()[8..]),
        &orphan,
        Some(Utc::now() + Duration::from_secs(3600)),
    );
    ledger(&store_b)
        .place_hold(&hold)
        .await
        .expect("the retention lands between mark and resume");

    // Replica B resumes the paused mark.
    let service = Arc::new(
        GcService::new(
            ledger(&store_b),
            Arc::clone(&content) as Arc<dyn BlobStore>,
            Duration::ZERO,
        )
        .expect("the file store reclaims"),
    );
    let pass = CoordinatedPass::new(
        service,
        PassConfig::new(scope.clone(), "worker-b", Duration::from_secs(30)),
    );
    let report = pass.run().await.expect("the resume pass");
    assert!(report.resumed, "the paused mark is resumed: {report:?}");
    assert_eq!(report.deleted, 0, "{report:?}");
    assert_eq!(report.held, 1, "{report:?}");
    assert_eq!(
        report.actions.get(&orphan.to_string()),
        Some(&PassAction::Held),
        "{report:?}"
    );
    let bytes = content
        .get(&orphan)
        .await
        .expect("the retained content stays readable");
    assert_eq!(bytes, held_bytes.as_bytes());
    assert!(
        ledger(&store_b)
            .deletion_of(&orphan)
            .await
            .expect("the tombstone read")
            .is_none(),
        "no withdrawal intent over retained content"
    );
}

/// AC2: the inverse order retains from the census; an expired retention
/// does not; releasing a retention placed after the mark lets the resume
/// sweep.
#[tokio::test]
async fn inverse_order_expiry_and_release_are_explicit_and_consistent() {
    let Some(client) = fresh_client().await else {
        return;
    };
    let store = open_store(client).await;
    let scope = account("ac2");
    let cas_root = uat_root().join(format!("cas-{scope}"));
    std::fs::create_dir_all(&cas_root).expect("the CAS directory");
    let content = Arc::new(FileBlobStore::new(&cas_root).expect("the file CAS"));

    let now = Utc::now();
    let held = content.put(b"held-before-mark").await.expect("held blob");
    let expired = content
        .put(b"expired-retention")
        .await
        .expect("expired blob");
    let released = content
        .put(b"released-retention")
        .await
        .expect("released blob");
    ledger(&store)
        .place_hold(&digest_hold(
            &format!("hold-ac2-active-{}", &nonce()[8..]),
            &held,
            Some(now + Duration::from_secs(3600)),
        ))
        .await
        .expect("active hold");
    ledger(&store)
        .place_hold(&digest_hold(
            &format!("hold-ac2-expired-{}", &nonce()[8..]),
            &expired,
            Some(now - Duration::from_secs(3600)),
        ))
        .await
        .expect("already-expired hold");

    // The released blob is marked first (its own paused mark), held, and
    // released again before any pass resumes it.
    let lease = ledger(&store)
        .claim_gc_pass(&scope, "worker-a", Duration::from_secs(2), Utc::now())
        .await
        .expect("claim");
    let run_id = format!("gc-ac2-{}", &nonce()[8..]);
    ledger(&store)
        .mark_run_fenced(
            &scope,
            &lease,
            &a_run(
                &scope,
                &run_id,
                lease.generation,
                vec![RunCandidate {
                    digest: released.clone(),
                    length: 18,
                }],
            ),
            std::slice::from_ref(&released),
        )
        .await
        .expect("the mark lands");
    let release_id = format!("hold-ac2-release-{}", &nonce()[8..]);
    ledger(&store)
        .place_hold(&digest_hold(&release_id, &released, None))
        .await
        .expect("hold placed after the mark");
    assert!(
        ledger(&store)
            .release_hold(&release_id)
            .await
            .expect("release"),
        "the release lands exactly once"
    );
    tokio::time::sleep(Duration::from_millis(2_500)).await;

    let service = Arc::new(
        GcService::new(
            ledger(&store),
            Arc::clone(&content) as Arc<dyn BlobStore>,
            Duration::ZERO,
        )
        .expect("the file store reclaims"),
    );
    let pass = CoordinatedPass::new(
        service,
        PassConfig::new(scope.clone(), "worker-b", Duration::from_secs(30)),
    );
    // The resume sweeps only the paused mark (the released blob); the
    // expired blob is not in that run, so a second, fresh pass is the one
    // whose census decides it.
    let report = pass.run().await.expect("the resume pass");
    assert!(report.resumed);
    assert_eq!(report.deleted, 1, "only the released blob: {report:?}");
    assert!(
        !content.exists(&released).await.expect("exists"),
        "a released retention does not retain"
    );
    let second = pass.run().await.expect("the fresh pass");
    assert_eq!(second.deleted, 1, "only the expired blob: {second:?}");
    assert!(
        content.exists(&held).await.expect("exists"),
        "the active retention retains"
    );
    assert!(
        !content.exists(&expired).await.expect("exists"),
        "an expired retention does not retain"
    );
    assert!(
        ledger(&store)
            .deletion_of(&held)
            .await
            .expect("read")
            .is_none()
    );
}

/// AC3: retention and withdrawal intent never both land for one digest —
/// sequentially in both orders, with an expired retention counting as no
/// retention, and concurrently from two writers.
#[tokio::test]
async fn a_hold_and_a_withdrawal_intent_never_both_land_on_the_real_ledger() {
    let Some(client_a) = fresh_client().await else {
        return;
    };
    let client_b = fresh_client().await.expect("the second writer connects");
    let store_a = open_store(client_a).await;
    let store_b = open_store(client_b).await;
    let scope = account("ac3");
    let lease = ledger(&store_a)
        .claim_gc_pass(&scope, "worker-a", Duration::from_secs(300), Utc::now())
        .await
        .expect("claim");

    let free = |tag: &str| ContentDigest::of_bytes(format!("ac3-{tag}-{}", nonce()).as_bytes());

    // Hold first: the intent over retained content is refused and leaves
    // no tombstone.
    let held = free("hold-first");
    ledger(&store_a)
        .place_hold(&digest_hold(
            &format!("hold-ac3-first-{}", &nonce()[8..]),
            &held,
            None,
        ))
        .await
        .expect("hold lands first");
    let wrote = ledger(&store_a)
        .record_deletion_fenced(&scope, &lease, &an_intent(&held, &scope, "gc-ac3"))
        .await;
    assert!(
        wrote.is_err(),
        "intent over retained content refused: {wrote:?}"
    );
    assert!(
        ledger(&store_a)
            .deletion_of(&held)
            .await
            .expect("read")
            .is_none()
    );

    // An already-expired retention is no retention: the intent lands.
    let stale = free("expired");
    ledger(&store_a)
        .place_hold(&digest_hold(
            &format!("hold-ac3-expired-{}", &nonce()[8..]),
            &stale,
            Some(Utc::now() - Duration::from_secs(3600)),
        ))
        .await
        .expect("expired hold lands");
    ledger(&store_a)
        .record_deletion_fenced(&scope, &lease, &an_intent(&stale, &scope, "gc-ac3"))
        .await
        .expect("the intent over an expired retention lands");
    assert!(
        ledger(&store_a)
            .deletion_of(&stale)
            .await
            .expect("read")
            .is_some()
    );

    // Intent first: the retention arrives too late and is refused.
    let raced = free("intent-first");
    ledger(&store_a)
        .record_deletion_fenced(&scope, &lease, &an_intent(&raced, &scope, "gc-ac3"))
        .await
        .expect("intent lands first");
    let late_id = format!("hold-ac3-late-{}", &nonce()[8..]);
    let placed = ledger(&store_b)
        .place_hold(&digest_hold(&late_id, &raced, None))
        .await;
    assert!(
        matches!(placed, Err(CatalogError::PreconditionFailed { .. })),
        "a retention after the intent is refused: {placed:?}"
    );

    // Concurrent writers, one digest per round: afterwards, never both an
    // active retention and a withdrawal trace for the same digest.
    for round in 0..6 {
        let contested = free(&format!("concurrent-{round}"));
        let hold = digest_hold(
            &format!("hold-ac3-race-{round}-{}", &nonce()[8..]),
            &contested,
            None,
        );
        let intent = an_intent(&contested, &scope, "gc-ac3-race");
        let hold_id = hold.id.clone();
        let ledger_a = ledger(&store_a);
        let ledger_b = ledger(&store_b);
        let scope_r = scope.clone();
        let lease_r = lease.clone();
        let (placed, wrote) = tokio::join!(
            async move { ledger_b.place_hold(&hold).await },
            async move {
                ledger_a
                    .record_deletion_fenced(&scope_r, &lease_r, &intent)
                    .await
            },
        );
        let hold_present = ledger(&store_a)
            .holds()
            .await
            .expect("holds")
            .iter()
            .any(|seen| seen.id == hold_id);
        let trace_present = ledger(&store_a)
            .deletion_of(&contested)
            .await
            .expect("read")
            .is_some();
        assert!(
            !(hold_present && trace_present),
            "round {round}: retention and withdrawal both landed (place={placed:?}, intent={wrote:?})"
        );
        assert!(
            hold_present ^ trace_present,
            "round {round}: exactly one side wins (hold={hold_present}, trace={trace_present})"
        );
    }
}
