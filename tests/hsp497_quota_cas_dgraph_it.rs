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

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{Duration as ChronoDuration, Utc};
use hodei_artifacts_api::quota::QuotaLimits;
use hodei_artifacts_api::quota_dgraph::{DgraphQuotaStore, QuotaObserved};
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
