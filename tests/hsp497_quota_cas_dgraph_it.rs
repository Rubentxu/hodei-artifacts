//! HSP-497: the CAS commit and the durable quota charge reconcile
//! through a receipt keyed by the content digest, written in the same
//! transaction as the charge.
//!
//! Gated on HODEI_GRAPH_IT_ENDPOINT like every IT of the stack, and
//! SERIALIZED. What it proves against the real engine:
//!
//! - **Two concurrent writers of one digest charge it once** (AC2):
//!   both reserve, both settle by digest at the same time; one creates
//!   the digest receipt and charges, the loser aborts on the receipt
//!   key, re-reads and settles its ticket at zero. A third account
//!   settling the same digest afterwards also charges zero -- a
//!   logical reference -- and the shared content is never deleted.
//! - **A crash between the CAS commit and the settlement is
//!   reconciled by the retry** (AC1): the first ticket dies unsettled
//!   (released, no charge, no digest receipt); the retry's settlement
//!   by digest lands the missing charge exactly once.
//! - **Losing the response of a confirmed consumption replays it**
//!   (AC2, pre-existing guarantee kept): the per-ticket receipt
//!   answers the re-delivery and the stored total does not move.
//! - **A legacy charge is adopted, never charged again** (HSP-507
//!   AC2): bytes really committed to a file CAS and charged by the
//!   old plain consumption (no digest receipt) are adopted by the
//!   new protocol at zero -- the digest receipt appears exactly
//!   once and the stored total does not move.
//! - **An expired intent reconciles against the real CAS without a
//!   new upload** (HSP-507 AC3): a crashed writer's declared intent
//!   completes its charge when the CAS confirms the commit, and its
//!   reservation simply goes back when the CAS does not hold the
//!   bytes. The CAS effect is a real `FileBlobStore`, never a
//!   comment standing in for it (AC4).
//! - **The blind sweep never destroys an intent** (HSP-507 review):
//!   `release_expired` releases plain dead tickets but leaves every
//!   ticket carrying a declared content standing for the CAS-aware
//!   reconciler, which then completes its charge exactly once.
//! - **Two live adopters of a legacy digest do not recharge it**
//!   (HSP-507 review): with both intents standing and no receipt,
//!   the first adoption settles zero and creates no receipt; the
//!   legacy charge stands exactly once.
//! - **A renewal between snapshot and release keeps the intent**
//!   (HSP-507 review): releasing an intent revalidates its expiry
//!   inside the transaction, so a ticket renewed after the
//!   reconciler listed it stays alive and pending under its new
//!   lease instead of being released plain.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{Duration as ChronoDuration, Utc};
use hodei_artifacts_api::quota::{ContentTransition, QuotaLimits};
use hodei_artifacts_api::quota_dgraph::{DgraphQuotaStore, QuotaObserved};
use hodei_evidence::domain::content::ContentDigest;
use hodei_hub::blob::{BlobStore, FileBlobStore};
use hodei_graph_client::schema::dql_string;
use hodei_graph_client::{GraphClient, GraphClientConfig, Tenant};
use serde_json::Value;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn the_limits() -> QuotaLimits {
    QuotaLimits {
        max_stored_bytes_per_account: Some(100_000),
        max_concurrent_uploads_per_account: None,
        retry_after_secs: 7,
    }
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
        eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set");
        return None;
    };
    let mut client = match GraphClient::connect(config.clone()).await {
        Ok(client) => client,
        Err(error) => panic!("Dgraph did not open: {error}"),
    };
    match client.login().await {
        Ok(()) => {}
        Err(error) => panic!("Dgraph did not log in: {error}"),
    }
    Some(Arc::new(client))
}

async fn open_store() -> Option<(Arc<GraphClient>, Arc<DgraphQuotaStore>)> {
    let client = fresh_client().await?;
    let store = DgraphQuotaStore::open(client.clone())
        .await
        .expect("the quota store opens on the validated schema");
    Some((client, Arc::new(store)))
}

fn run_tenant(tag: &str) -> Tenant {
    static RUN: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock moves")
        .as_nanos() as u64;
    let name = format!(
        "hsp497-{tag}-{}-{}",
        nanos,
        RUN.fetch_add(1, Ordering::SeqCst)
    );
    Tenant::new(&name).expect("the run tenant is valid")
}

fn ledger_key_of(tenant: &Tenant, account: &str) -> String {
    let scope = DgraphQuotaStore::scope_of(tenant, account).expect("the scope is valid");
    hodei_graph_client::guard_key(&scope)
}

/// How many receipt nodes the graph holds under one receipt key.
async fn receipt_copies(client: &GraphClient, receipt_key: &str) -> usize {
    let query = format!(
        "{{ q(func: eq(hodei.quota.receipt.key, {key})) {{ uid }} }}",
        key = dql_string(receipt_key),
    );
    let response = client
        .execute_dql(&query)
        .await
        .expect("the receipt count answers");
    response
        .json
        .get("q")
        .and_then(Value::as_array)
        .map(|nodes| nodes.len())
        .unwrap_or(0)
}

/// Reserves one ticket against the ledger as it stands now.
async fn reserve(
    store: &DgraphQuotaStore,
    tenant: &Tenant,
    account: &str,
    ticket: &str,
    declared: u64,
    limits: &QuotaLimits,
) -> QuotaObserved {
    let observed = store
        .observe(tenant, account)
        .await
        .expect("the ledger reads");
    store
        .reserve(
            tenant,
            account,
            ticket,
            &observed,
            Some(declared),
            limits,
            "worker",
            Utc::now() + ChronoDuration::seconds(120),
        )
        .await
        .expect("the reservation commits");
    store
        .observe(tenant, account)
        .await
        .expect("the ledger reads")
}

/// A real file CAS in a fresh temp directory: the CAS effect in the
/// HSP-507 tests below is this store's, not a comment about one.
fn cas_store(tag: &str) -> (std::path::PathBuf, FileBlobStore) {
    static RUN: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock moves")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "hsp507-cas-{tag}-{nanos}-{}",
        RUN.fetch_add(1, Ordering::SeqCst)
    ));
    let store = FileBlobStore::new(&dir).expect("the file CAS opens");
    (dir, store)
}

/// Reserves one ticket whose lease already died at `lease_until`:
/// the crashed writer's reservation, left behind unsettled.
async fn reserve_expiring(
    store: &DgraphQuotaStore,
    tenant: &Tenant,
    account: &str,
    ticket: &str,
    declared: u64,
    limits: &QuotaLimits,
    lease_until: chrono::DateTime<Utc>,
) -> QuotaObserved {
    let observed = store
        .observe(tenant, account)
        .await
        .expect("the ledger reads");
    store
        .reserve(
            tenant,
            account,
            ticket,
            &observed,
            Some(declared),
            limits,
            "worker",
            lease_until,
        )
        .await
        .expect("the reservation commits");
    store
        .observe(tenant, account)
        .await
        .expect("the ledger reads")
}

const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[tokio::test]
async fn two_concurrent_writers_of_one_digest_charge_it_once() {
    let Some((client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = run_tenant("race");
    let limits = the_limits();
    let now = Utc::now();

    reserve(&store, &tenant, "acct-a", "writer-one", 400, &limits).await;
    reserve(&store, &tenant, "acct-a", "writer-two", 400, &limits).await;

    // Both writers committed the same content to the CAS already; now
    // both settle by digest, truly concurrently.
    let one = store.clone();
    let two = store.clone();
    let (first, second) = tokio::join!(
        one.consume_content(&tenant, "acct-a", "writer-one", 400, "writer-one", DIGEST, now),
        two.consume_content(&tenant, "acct-a", "writer-two", 400, "writer-two", DIGEST, now),
    );
    let first = first.expect("the first settlement commits");
    let second = second.expect("the second settlement commits");
    assert_ne!(
        first.stored.max(second.stored),
        800,
        "the physical bytes are charged once, never twice: {first:?} {second:?}"
    );
    let after = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    assert_eq!(after.stored, 400, "one physical blob, charged once");
    assert_eq!(after.in_flight, 0, "both reservations settled");
    assert_eq!(after.active, 0);

    let digest_key = format!("{}/receipts/{DIGEST}", ledger_key_of(&tenant, "cas"));
    assert_eq!(
        receipt_copies(&client, &digest_key).await,
        1,
        "exactly one digest receipt explains the charge"
    );

    // A logical reference from another account charges zero and the
    // shared content (its receipt) is never deleted by settling.
    reserve(&store, &tenant, "acct-b", "writer-three", 400, &limits).await;
    let third = store
        .consume_content(
            &tenant,
            "acct-b",
            "writer-three",
            400,
            "writer-three",
            DIGEST,
            Utc::now(),
        )
        .await
        .expect("the reference settles");
    assert_eq!(third.stored, 0, "already-settled content adds no bytes");
    let bob = store
        .observe(&tenant, "acct-b")
        .await
        .expect("the ledger reads");
    assert_eq!(bob.stored, 0);
    assert_eq!(
        receipt_copies(&client, &digest_key).await,
        1,
        "settling a reference never deletes the shared content's receipt"
    );
}

#[tokio::test]
async fn a_crash_between_cas_commit_and_settle_is_reconciled_by_the_retry() {
    let Some((client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = run_tenant("crash");
    let limits = the_limits();
    let digest_key = format!("{}/receipts/{DIGEST}", ledger_key_of(&tenant, "cas"));

    // Writer one: CAS commit landed (nothing to do here), then the
    // worker died before settling: its reservation is released and no
    // charge exists anywhere.
    reserve(&store, &tenant, "acct-a", "crashed-writer", 400, &limits).await;
    assert!(
        store
            .release(&tenant, "acct-a", "crashed-writer")
            .await
            .expect("the dead reservation releases"),
        "the unsettled reservation was released"
    );
    let stranded = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    assert_eq!(stranded.stored, 0, "no charge landed before the crash");
    assert_eq!(
        receipt_copies(&client, &digest_key).await,
        0,
        "no digest receipt stands yet -- the retry must reconcile"
    );

    // The retry uploads again and settles by digest: the missing
    // charge lands exactly once.
    reserve(&store, &tenant, "acct-a", "retry-writer", 400, &limits).await;
    let retried = store
        .consume_content(
            &tenant,
            "acct-a",
            "retry-writer",
            400,
            "retry-writer",
            DIGEST,
            Utc::now(),
        )
        .await
        .expect("the retry settles");
    assert!(!retried.replayed);
    assert_eq!(retried.stored, 400, "the retry reconciles the lost charge");
    assert_eq!(receipt_copies(&client, &digest_key).await, 1);

    // A further attempt is a plain logical reference.
    reserve(&store, &tenant, "acct-a", "third-writer", 400, &limits).await;
    let third = store
        .consume_content(
            &tenant,
            "acct-a",
            "third-writer",
            400,
            "third-writer",
            DIGEST,
            Utc::now(),
        )
        .await
        .expect("the third attempt settles");
    assert_eq!(third.stored, 400, "settled content is not charged again");
}

#[tokio::test]
async fn losing_a_confirmed_consumption_response_replays_it_exactly_once() {
    let Some((_client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = run_tenant("lost-ack");
    let limits = the_limits();
    let now = Utc::now();

    reserve(&store, &tenant, "acct-a", "the-writer", 400, &limits).await;
    let consumed = store
        .consume_content(&tenant, "acct-a", "the-writer", 400, "the-writer", DIGEST, now)
        .await
        .expect("the consumption commits");
    assert!(!consumed.replayed);
    assert_eq!(consumed.stored, 400);

    // The response was lost; the re-delivery of the same consumption
    // finds the ticket receipt and replays: exactly that one charge.
    let again = store
        .consume_content(&tenant, "acct-a", "the-writer", 400, "the-writer", DIGEST, now)
        .await
        .expect("the re-delivery replays");
    assert!(again.replayed, "the lost-ACK re-delivery replays the receipt");
    assert_eq!(again.stored, 400, "the confirmed charge stands once");

    let after = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    assert_eq!(after.stored, 400);
    assert_eq!(after.in_flight, 0);
    assert_eq!(after.active, 0);
}

/// HSP-507 (AC2) -- the legacy transition against the real CAS and
/// the real ledger: bytes committed to the file CAS and charged by
/// the old plain consumption (which wrote no digest receipt) are
/// adopted by the new protocol at zero. The receipt appears exactly
/// once, the stored total never moves, and a later `consume_content`
/// is a plain logical reference.
#[tokio::test]
async fn a_legacy_charge_is_adopted_once_never_charged_again() {
    let Some((client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = run_tenant("legacy");
    let limits = the_limits();
    let now = Utc::now();

    let (dir, cas) = cas_store("legacy");
    let bytes = vec![7u8; 400];
    let digest = ContentDigest::of_bytes(&bytes);
    let committed = cas.put(&bytes).await.expect("the CAS commit lands");
    assert_eq!(committed, digest);
    assert!(cas.exists(&digest).await.expect("the CAS answers"));

    // The legacy writer: plain consumption by size, no digest receipt.
    reserve(&store, &tenant, "acct-a", "legacy-writer", 400, &limits).await;
    let legacy = store
        .consume(&tenant, "acct-a", "legacy-writer", 400, "legacy-writer", now)
        .await
        .expect("the legacy consumption commits");
    assert_eq!(legacy.stored, 400);
    let digest_key = format!("{}/receipts/{}", ledger_key_of(&tenant, "cas"), digest.value);
    assert_eq!(
        receipt_copies(&client, &digest_key).await,
        0,
        "the old protocol left no digest receipt"
    );

    // The new writer finds the blob already in the CAS and adopts it:
    // the receipt is created at zero and the charge stands once.
    reserve(&store, &tenant, "acct-a", "new-writer", 400, &limits).await;
    store
        .declare_content(
            &tenant,
            "acct-a",
            "new-writer",
            &digest.value,
            400,
            ContentTransition::Adopt,
            now + ChronoDuration::seconds(120),
            now,
        )
        .await
        .expect("the intent declares");
    let adopted = store
        .adopt_content(&tenant, "acct-a", "new-writer", 400, "new-writer", &digest.value, now)
        .await
        .expect("the adoption settles");
    assert_eq!(adopted.stored, 400, "adoption does not move the stored total");
    let after_adopt = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    assert_eq!(after_adopt.stored, 400, "the legacy charge stands exactly once");
    assert_eq!(
        receipt_copies(&client, &digest_key).await,
        1,
        "adoption creates the digest receipt exactly once"
    );

    // A later settlement by digest is a logical reference.
    reserve(&store, &tenant, "acct-a", "third-writer", 400, &limits).await;
    store
        .consume_content(
            &tenant,
            "acct-a",
            "third-writer",
            400,
            "third-writer",
            &digest.value,
            Utc::now(),
        )
        .await
        .expect("the reference settles");
    let after_third = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    assert_eq!(after_third.stored, 400);
    assert_eq!(receipt_copies(&client, &digest_key).await, 1);

    let _ = std::fs::remove_dir_all(&dir);
}

/// HSP-507 (AC3) -- an expired intent reconciles CAS and ledger
/// without a new upload: the crashed writer declared its intent and
/// its CAS commit really landed (file CAS), then it died before
/// settling. The reconciler's CAS check confirms the bytes, the
/// intent completion lands the charge exactly once, and a second
/// completion changes nothing. An intent whose bytes the CAS does
/// not hold simply releases its reservation -- no charge, no
/// deletion of shared content.
#[tokio::test]
async fn an_expired_intent_reconciles_cas_and_ledger_without_a_new_upload() {
    let Some((client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = run_tenant("intent");
    let limits = the_limits();
    let now = Utc::now();
    let t0 = now - ChronoDuration::seconds(300);
    let expired_lease = t0 + ChronoDuration::seconds(120);

    let (dir, cas) = cas_store("intent");
    let bytes = vec![9u8; 400];
    let digest = ContentDigest::of_bytes(&bytes);
    cas.put(&bytes).await.expect("the crashed commit landed in the CAS");
    assert!(cas.exists(&digest).await.expect("the CAS answers"));

    // The crashed writer: reserved, intent declared while its lease
    // was alive, CAS committed -- then silence. No settlement.
    reserve_expiring(&store, &tenant, "acct-a", "crashed-writer", 400, &limits, expired_lease)
        .await;
    store
        .declare_content(
            &tenant,
            "acct-a",
            "crashed-writer",
            &digest.value,
            400,
            ContentTransition::Settle,
            expired_lease,
            t0,
        )
        .await
        .expect("the intent declared before the crash");
    let stranded = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    assert_eq!(stranded.stored, 0, "the crash left no charge");

    // The reconciler asks; the CAS confirms the commit landed.
    let pending = store
        .pending_content_intents(&tenant, now)
        .await
        .expect("the pending intents list");
    assert_eq!(
        pending
            .iter()
            .find(|intent| intent.ticket == "crashed-writer")
            .map(|intent| (intent.content_id.clone(), intent.length)),
        Some((digest.value.clone(), 400)),
        "the crashed intent is the one the reconciler owes an answer"
    );
    assert!(cas.exists(&digest).await.expect("the CAS answers"));
    assert!(
        store
            .complete_content_intent(
                &tenant,
                "acct-a",
                "crashed-writer",
                &digest.value,
                400,
                "crashed-writer",
                now,
            )
            .await
            .expect("the intent completes"),
        "the CAS-confirmed intent resolves"
    );
    let after = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    assert_eq!(after.stored, 400, "the missing charge landed without a new upload");
    assert_eq!(after.in_flight, 0, "the dead reservation settled");
    let digest_key = format!("{}/receipts/{}", ledger_key_of(&tenant, "cas"), digest.value);
    assert_eq!(receipt_copies(&client, &digest_key).await, 1);

    // Re-driving the completion is a constata: still exactly one charge.
    assert!(
        store
            .complete_content_intent(
                &tenant,
                "acct-a",
                "crashed-writer",
                &digest.value,
                400,
                "crashed-writer",
                now,
            )
            .await
            .expect("the re-drive answers"),
        "the resolved intent stays resolved"
    );
    let again = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    assert_eq!(again.stored, 400);

    // An intent whose commit never landed: the CAS does not hold the
    // bytes, so the reservation goes back and nothing is charged.
    let absent = ContentDigest::of_bytes(b"never committed");
    reserve_expiring(&store, &tenant, "acct-a", "absent-writer", 240, &limits, expired_lease)
        .await;
    store
        .declare_content(
            &tenant,
            "acct-a",
            "absent-writer",
            &absent.value,
            240,
            ContentTransition::Settle,
            expired_lease,
            t0,
        )
        .await
        .expect("the absent intent declares");
    assert!(
        !cas.exists(&absent).await.expect("the CAS answers"),
        "the absent commit really is absent"
    );
    assert!(
        store
            .release(&tenant, "acct-a", "absent-writer")
            .await
            .expect("the dead reservation releases"),
        "the uncommitted intent's room comes back"
    );
    let end = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    assert_eq!(end.stored, 400, "no charge for bytes the CAS never held");
    assert_eq!(end.in_flight, 0);
    let pending_after = store
        .pending_content_intents(&tenant, now)
        .await
        .expect("the pending intents list");
    assert!(
        pending_after.is_empty(),
        "no intent is left owing an answer: {pending_after:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// HSP-507 review -- the blind release sweep runs every minute with a
/// 300 s lease, so it must never destroy an intent: a ticket carrying
/// a declared content survives `release_expired` (a plain dead ticket
/// beside it does not), stays pending, and the CAS-aware completion
/// then lands its charge exactly once.
#[tokio::test]
async fn an_expired_intent_survives_the_blind_sweep_and_completes_once() {
    let Some((client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = run_tenant("sweep");
    let limits = the_limits();
    let now = Utc::now();
    let t0 = now - ChronoDuration::seconds(300);
    let expired_lease = t0 + ChronoDuration::seconds(120);

    let (dir, cas) = cas_store("sweep");
    let bytes = vec![11u8; 400];
    let digest = ContentDigest::of_bytes(&bytes);
    cas.put(&bytes).await.expect("the crashed commit landed in the CAS");

    // The crashed writer: intent declared, CAS committed, no settle.
    reserve_expiring(
        &store,
        &tenant,
        "acct-a",
        "crashed-writer",
        400,
        &limits,
        expired_lease,
    )
    .await;
    store
        .declare_content(
            &tenant,
            "acct-a",
            "crashed-writer",
            &digest.value,
            400,
            ContentTransition::Settle,
            expired_lease,
            t0,
        )
        .await
        .expect("the intent declared before the crash");
    // Beside it, a plain dead ticket with no declared content.
    reserve_expiring(&store, &tenant, "acct-a", "plain-dead", 120, &limits, expired_lease).await;

    // The blind sweep: the plain ticket goes back; the intent stands.
    let released = store
        .release_expired(now)
        .await
        .expect("the sweep answers");
    assert!(
        released.iter().any(|key| key.ends_with("plain-dead")),
        "the plain dead ticket is released by the sweep: {released:?}"
    );
    assert!(
        !released.iter().any(|key| key.ends_with("crashed-writer")),
        "the ticket carrying content is excluded from the sweep: {released:?}"
    );
    let pending = store
        .pending_content_intents(&tenant, now)
        .await
        .expect("the pending intents list");
    assert!(
        pending.iter().any(|intent| intent.ticket == "crashed-writer"),
        "the intent survives the sweep still pending: {pending:?}"
    );
    let stranded = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    assert_eq!(stranded.stored, 0, "the sweep landed no charge");

    // The CAS-aware reconciler completes it -- exactly once.
    assert!(cas.exists(&digest).await.expect("the CAS answers"));
    assert!(
        store
            .complete_content_intent(
                &tenant,
                "acct-a",
                "crashed-writer",
                &digest.value,
                400,
                "crashed-writer",
                now,
            )
            .await
            .expect("the intent completes"),
        "the CAS-confirmed intent resolves"
    );
    let after = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    assert_eq!(after.stored, 400, "the charge landed once, without a new upload");
    let digest_key = format!("{}/receipts/{}", ledger_key_of(&tenant, "cas"), digest.value);
    assert_eq!(receipt_copies(&client, &digest_key).await, 1);
    assert!(
        store
            .complete_content_intent(
                &tenant,
                "acct-a",
                "crashed-writer",
                &digest.value,
                400,
                "crashed-writer",
                now,
            )
            .await
            .expect("the re-drive answers"),
        "the resolved intent stays resolved"
    );
    let again = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    assert_eq!(again.stored, 400, "still exactly one charge");

    let _ = std::fs::remove_dir_all(&dir);
}

/// HSP-507 review -- two live adopters of one legacy digest (charged
/// by the old plain protocol, no digest receipt) with both intents
/// standing: the first adoption settles zero and creates **no**
/// receipt (it defers to the standing intent), so the already-paid
/// legacy charge is never charged a second time between them.
#[tokio::test]
async fn two_live_adopters_of_a_legacy_digest_do_not_recharge_it() {
    let Some((client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = run_tenant("adopters");
    let limits = the_limits();
    let now = Utc::now();

    let (dir, cas) = cas_store("adopters");
    let bytes = vec![13u8; 400];
    let digest = ContentDigest::of_bytes(&bytes);
    cas.put(&bytes).await.expect("the legacy commit landed in the CAS");

    // The legacy writer: plain consumption by size, no digest receipt.
    reserve(&store, &tenant, "acct-a", "legacy-writer", 400, &limits).await;
    store
        .consume(&tenant, "acct-a", "legacy-writer", 400, "legacy-writer", now)
        .await
        .expect("the legacy consumption commits");
    let digest_key = format!("{}/receipts/{}", ledger_key_of(&tenant, "cas"), digest.value);
    assert_eq!(receipt_copies(&client, &digest_key).await, 0);

    // Both adopters declare their intents while both are still live,
    // so each adoption sees the other's intent standing.
    for ticket in ["adopter-one", "adopter-two"] {
        reserve(&store, &tenant, "acct-a", ticket, 400, &limits).await;
        store
            .declare_content(
                &tenant,
                "acct-a",
                ticket,
                &digest.value,
                400,
                ContentTransition::Adopt,
                now + ChronoDuration::seconds(120),
                now,
            )
            .await
            .expect("the adopter's intent declares");
    }

    store
        .adopt_content(&tenant, "acct-a", "adopter-one", 400, "adopter-one", &digest.value, now)
        .await
        .expect("the first adoption settles");
    let after_first = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    assert_eq!(
        after_first.stored, 400,
        "the first adopter defers instead of charging the legacy bytes again"
    );
    assert_eq!(
        receipt_copies(&client, &digest_key).await,
        0,
        "no receipt is created while another intent stands"
    );

    store
        .adopt_content(&tenant, "acct-a", "adopter-two", 400, "adopter-two", &digest.value, now)
        .await
        .expect("the second adoption settles");
    let after_second = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    assert_eq!(after_second.stored, 400, "the legacy charge stands exactly once");
    assert_eq!(
        receipt_copies(&client, &digest_key).await,
        1,
        "with no intent left standing, the receipt appears once, at zero"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// HSP-507 review -- a renewal that lands between the reconciler's
/// snapshot and the release must keep the ticket alive: the intent
/// release revalidates the expiry inside its transaction, so the
/// renewed ticket is neither released nor lost from pending; once
/// the renewed lease itself dies, the release answers it.
#[tokio::test]
async fn a_renewal_between_snapshot_and_release_leaves_the_intent_alive() {
    let Some((client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = run_tenant("renewal");
    let limits = the_limits();
    let now = Utc::now();
    let t0 = now - ChronoDuration::seconds(300);
    let original_lease = t0 + ChronoDuration::seconds(120);
    let renewed_lease = original_lease + ChronoDuration::seconds(600);

    // An intent whose bytes the CAS does not hold: the release path.
    let absent = ContentDigest::of_bytes(b"never committed renewal");
    reserve_expiring(
        &store,
        &tenant,
        "acct-a",
        "renewed-writer",
        240,
        &limits,
        original_lease,
    )
    .await;
    store
        .declare_content(
            &tenant,
            "acct-a",
            "renewed-writer",
            &absent.value,
            240,
            ContentTransition::Settle,
            original_lease,
            t0,
        )
        .await
        .expect("the intent declares");

    // The reconciler's snapshot lists it as expired...
    let snapshot_at = original_lease + ChronoDuration::seconds(60);
    let pending = store
        .pending_content_intents(&tenant, snapshot_at)
        .await
        .expect("the pending intents list");
    assert!(
        pending.iter().any(|intent| intent.ticket == "renewed-writer"),
        "the snapshot owes this intent an answer: {pending:?}"
    );

    // ...but the still-live worker renews its lease in between (the
    // pin is taken at a moment when the original lease stood).
    store
        .pin(
            &tenant,
            "acct-a",
            "renewed-writer",
            240,
            &limits,
            renewed_lease,
            t0 + ChronoDuration::seconds(60),
        )
        .await
        .expect("the renewal lands");

    // The release driven from the stale snapshot must not kill it.
    let release_at = original_lease + ChronoDuration::seconds(120);
    assert!(
        !store
            .release_content_intent(&tenant, "acct-a", "renewed-writer", release_at)
            .await
            .expect("the intent release answers"),
        "a renewed ticket is not released from under its owner"
    );
    let pending_after = store
        .pending_content_intents(&tenant, release_at)
        .await
        .expect("the pending intents list");
    assert!(
        !pending_after
            .iter()
            .any(|intent| intent.ticket == "renewed-writer"),
        "the renewed ticket is alive, not pending: {pending_after:?}"
    );
    let alive = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    assert_eq!(alive.in_flight, 240, "the reservation still stands");
    assert_eq!(alive.active, 1);

    // Once the renewed lease itself dies, the same release answers.
    let after_renewal = renewed_lease + ChronoDuration::seconds(60);
    assert!(
        store
            .release_content_intent(&tenant, "acct-a", "renewed-writer", after_renewal)
            .await
            .expect("the intent release answers"),
        "the expired-under-its-new-lease intent releases"
    );
    let end = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    assert_eq!(end.in_flight, 0, "the room came back");
    assert_eq!(end.stored, 0, "no charge for bytes the CAS never held");
    let digest_key = format!("{}/receipts/{}", ledger_key_of(&tenant, "cas"), absent.value);
    assert_eq!(receipt_copies(&client, &digest_key).await, 0);
}
