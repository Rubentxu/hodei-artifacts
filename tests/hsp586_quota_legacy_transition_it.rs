//! HSP-586 transition table: legacy charge (bytes imputed without a
//! digest receipt) crossed with an interruption after declaring the
//! durable intent.
//!
//! Gated on `HODEI_GRAPH_IT_ENDPOINT` like every IT of the stack;
//! with `HODEI_REQUIRE_IT=1` a missing endpoint FAILS instead of
//! skipping. SERIALIZED. Each test prints its observed transition
//! (final stored bytes, pending intents, digest receipts) before
//! asserting the correct outcome, so a failure records the defect.
//!
//! - T1 (AC1): legacy 400 without receipt, one adopter declares and
//!   dies after declaring, the lease expires, the intent completes
//!   twice. Correct: still 400, no pending reserve, receipt at zero.
//! - T4: legacy, two adopters declare and die, both intents complete.
//!   Correct: still 400.
//! - T5: legacy, one adopter dies after declaring, a second adopter
//!   adopts live (deferring), then the dead intent completes.
//!   Correct: still 400.
//! - T6 (control): a really new object, its writer dies after
//!   declaring and committing to the CAS, the intent completes
//!   twice. Correct: charged exactly once (400).
//! - T8 (AC2): a really new object whose introducer lost the
//!   confirmation (died after declaring), two concurrent adopters
//!   from other accounts adopt live, then the intent completes.
//!   Correct: the physical bytes are charged once, to the
//!   introducer's account; adopters stay at zero.
//! - T9 (AC1/AC2): legacy charged to acct-a, an adopter of acct-b
//!   declares and dies, the intent completes. Correct: acct-a keeps
//!   400 and acct-b stays at zero -- no cross-account imputation.
//! - T10 (control): new object, introducer dies after declaring, an
//!   adopter of another account adopts live deferring, the intent
//!   completes. Correct: introducer 400 once, adopter zero.
//! - T11: new object, introducer and adopter both declare and die;
//!   the reconciler completes the adopter first, then the
//!   introducer. Correct: 400 charged to the introducer, adopter
//!   zero, exactly one receipt.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{Duration as ChronoDuration, Utc};
use hodei_artifacts_api::quota::{ContentTransition, QuotaLimits};
use hodei_artifacts_api::quota_dgraph::{DgraphQuotaStore, QuotaGraphError, QuotaObserved};
use hodei_evidence::domain::content::ContentDigest;
use hodei_graph_client::schema::dql_string;
use hodei_graph_client::{GraphClient, GraphClientConfig, Tenant};
use hodei_hub::blob::{BlobStore, FileBlobStore};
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

async fn open_store() -> Option<(Arc<GraphClient>, Arc<DgraphQuotaStore>)> {
    let Some(config) = config_from_env() else {
        assert_ne!(
            std::env::var("HODEI_REQUIRE_IT").as_deref(),
            Ok("1"),
            "HODEI_REQUIRE_IT=1 but HODEI_GRAPH_IT_ENDPOINT is not set: a skipped IT is a false green"
        );
        eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set");
        return None;
    };
    let mut client = match GraphClient::connect(config).await {
        Ok(client) => client,
        Err(error) => panic!("Dgraph did not open: {error}"),
    };
    match client.login().await {
        Ok(()) => {}
        Err(error) => panic!("Dgraph did not log in: {error}"),
    }
    let client = Arc::new(client);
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
        "hsp586-{tag}-{}-{}",
        nanos,
        RUN.fetch_add(1, Ordering::SeqCst)
    );
    Tenant::new(&name).expect("the run tenant is valid")
}

fn ledger_key_of(tenant: &Tenant, account: &str) -> String {
    let scope = DgraphQuotaStore::scope_of(tenant, account).expect("the scope is valid");
    hodei_graph_client::guard_key(&scope)
}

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

fn cas_store(tag: &str) -> (std::path::PathBuf, FileBlobStore) {
    static RUN: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock moves")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "hsp586-cas-{tag}-{nanos}-{}",
        RUN.fetch_add(1, Ordering::SeqCst)
    ));
    let store = FileBlobStore::new(&dir).expect("the file CAS opens");
    (dir, store)
}

/// Lands the legacy charge: real bytes in the file CAS, charged by
/// the old plain consumption (no digest receipt).
async fn legacy_charge(
    client: &GraphClient,
    store: &DgraphQuotaStore,
    tenant: &Tenant,
    account: &str,
    limits: &QuotaLimits,
    cas: &FileBlobStore,
    fill: u8,
) -> ContentDigest {
    let bytes = vec![fill; 400];
    let digest = ContentDigest::of_bytes(&bytes);
    cas.put(&bytes).await.expect("the legacy commit lands");
    reserve(store, tenant, account, "legacy-writer", 400, limits).await;
    store
        .consume(
            tenant,
            account,
            "legacy-writer",
            400,
            "legacy-writer",
            Utc::now(),
        )
        .await
        .expect("the legacy consumption commits");
    let digest_key = format!("{}/receipts/{}", ledger_key_of(tenant, "cas"), digest.value);
    assert_eq!(
        receipt_copies(client, &digest_key).await,
        0,
        "precondition: the legacy charge left no digest receipt"
    );
    digest
}

/// T1 (AC1): legacy 400 without receipt; one adopter declares and
/// dies after declaring; expiry; reconcile twice.
#[tokio::test]
async fn t1_legacy_adopter_dies_after_declaring_reconciles_twice() {
    let Some((client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = run_tenant("t1");
    let limits = the_limits();
    let now = Utc::now();
    let t0 = now - ChronoDuration::seconds(300);
    let expired_lease = t0 + ChronoDuration::seconds(120);

    let (dir, cas) = cas_store("t1");
    let digest = legacy_charge(&client, &store, &tenant, "acct-a", &limits, &cas, 21).await;

    reserve_expiring(
        &store,
        &tenant,
        "acct-a",
        "adopter",
        400,
        &limits,
        expired_lease,
    )
    .await;
    store
        .declare_content(
            &tenant,
            "acct-a",
            "adopter",
            &digest.value,
            400,
            ContentTransition::Adopt,
            expired_lease,
            t0,
        )
        .await
        .expect("the adopter intent declares");
    // Death after declaring: no adoption, no settlement.

    for _ in 0..2 {
        assert!(
            store
                .complete_content_intent(
                    &tenant,
                    "acct-a",
                    "adopter",
                    &digest.value,
                    400,
                    "adopter",
                    now
                )
                .await
                .expect("the intent completes"),
            "the CAS-confirmed intent resolves"
        );
    }
    let after = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    let pending = store
        .pending_content_intents(&tenant, now)
        .await
        .expect("the pending intents list");
    let digest_key = format!(
        "{}/receipts/{}",
        ledger_key_of(&tenant, "cas"),
        digest.value
    );
    let receipts = receipt_copies(&client, &digest_key).await;
    eprintln!(
        "T1 observed stored={} in_flight={} active={} pending={} receipts={}",
        after.stored,
        after.in_flight,
        after.active,
        pending.len(),
        receipts
    );
    assert_eq!(
        after.stored, 400,
        "AC1: the legacy charge stands exactly once"
    );
    assert_eq!(after.in_flight, 0, "AC1: no reserve stays pending");
    assert_eq!(after.active, 0);
    assert!(
        pending.is_empty(),
        "AC1: no intent stays pending: {pending:?}"
    );
    assert_eq!(
        receipts, 1,
        "the adoption transition creates the receipt once, at zero"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// T4: legacy; two adopters declare and die; both intents complete.
#[tokio::test]
async fn t4_two_dead_adopters_of_a_legacy_digest_reconcile_once() {
    let Some((client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = run_tenant("t4");
    let limits = the_limits();
    let now = Utc::now();
    let t0 = now - ChronoDuration::seconds(300);
    let expired_lease = t0 + ChronoDuration::seconds(120);

    let (dir, cas) = cas_store("t4");
    let digest = legacy_charge(&client, &store, &tenant, "acct-a", &limits, &cas, 22).await;

    for ticket in ["adopter-one", "adopter-two"] {
        reserve_expiring(
            &store,
            &tenant,
            "acct-a",
            ticket,
            400,
            &limits,
            expired_lease,
        )
        .await;
        store
            .declare_content(
                &tenant,
                "acct-a",
                ticket,
                &digest.value,
                400,
                ContentTransition::Adopt,
                expired_lease,
                t0,
            )
            .await
            .expect("the adopter intent declares");
    }
    for ticket in ["adopter-one", "adopter-two"] {
        assert!(
            store
                .complete_content_intent(&tenant, "acct-a", ticket, &digest.value, 400, ticket, now)
                .await
                .expect("the intent completes"),
            "the CAS-confirmed intent resolves"
        );
    }
    let after = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    let pending = store
        .pending_content_intents(&tenant, now)
        .await
        .expect("the pending intents list");
    let digest_key = format!(
        "{}/receipts/{}",
        ledger_key_of(&tenant, "cas"),
        digest.value
    );
    let receipts = receipt_copies(&client, &digest_key).await;
    eprintln!(
        "T4 observed stored={} in_flight={} active={} pending={} receipts={}",
        after.stored,
        after.in_flight,
        after.active,
        pending.len(),
        receipts
    );
    assert_eq!(
        after.stored, 400,
        "two dead adopters never recharge the legacy bytes"
    );
    assert_eq!(after.in_flight, 0);
    assert!(pending.is_empty(), "no intent stays pending: {pending:?}");
    assert_eq!(receipts, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// T6 (control): a really new object; its writer declares, commits
/// to the CAS and dies before settling; the intent completes twice.
#[tokio::test]
async fn t6_new_object_dead_intent_completes_once() {
    let Some((client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = run_tenant("t6");
    let limits = the_limits();
    let now = Utc::now();
    let t0 = now - ChronoDuration::seconds(300);
    let expired_lease = t0 + ChronoDuration::seconds(120);

    let (dir, cas) = cas_store("t6");
    let bytes = vec![24u8; 400];
    let digest = ContentDigest::of_bytes(&bytes);
    cas.put(&bytes).await.expect("the crashed commit landed");

    reserve_expiring(
        &store,
        &tenant,
        "acct-a",
        "introducer",
        400,
        &limits,
        expired_lease,
    )
    .await;
    store
        .declare_content(
            &tenant,
            "acct-a",
            "introducer",
            &digest.value,
            400,
            ContentTransition::Settle,
            expired_lease,
            t0,
        )
        .await
        .expect("the introducer intent declares");

    for _ in 0..2 {
        assert!(
            store
                .complete_content_intent(
                    &tenant,
                    "acct-a",
                    "introducer",
                    &digest.value,
                    400,
                    "introducer",
                    now
                )
                .await
                .expect("the intent completes"),
            "the CAS-confirmed intent resolves"
        );
    }
    let after = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    let pending = store
        .pending_content_intents(&tenant, now)
        .await
        .expect("the pending intents list");
    let digest_key = format!(
        "{}/receipts/{}",
        ledger_key_of(&tenant, "cas"),
        digest.value
    );
    let receipts = receipt_copies(&client, &digest_key).await;
    eprintln!(
        "T6 observed stored={} in_flight={} active={} pending={} receipts={}",
        after.stored,
        after.in_flight,
        after.active,
        pending.len(),
        receipts
    );
    assert_eq!(after.stored, 400, "a new object is charged exactly once");
    assert_eq!(after.in_flight, 0);
    assert!(pending.is_empty(), "no intent stays pending: {pending:?}");
    assert_eq!(receipts, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// T9 (AC1/AC2): legacy charged to acct-a; an adopter of acct-b
/// declares and dies after declaring; the intent completes.
#[tokio::test]
async fn t9_legacy_adopter_of_another_account_never_charges_it() {
    let Some((client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = run_tenant("t9");
    let limits = the_limits();
    let now = Utc::now();
    let t0 = now - ChronoDuration::seconds(300);
    let expired_lease = t0 + ChronoDuration::seconds(120);

    let (dir, cas) = cas_store("t9");
    let digest = legacy_charge(&client, &store, &tenant, "acct-a", &limits, &cas, 25).await;

    reserve_expiring(
        &store,
        &tenant,
        "acct-b",
        "adopter",
        400,
        &limits,
        expired_lease,
    )
    .await;
    store
        .declare_content(
            &tenant,
            "acct-b",
            "adopter",
            &digest.value,
            400,
            ContentTransition::Adopt,
            expired_lease,
            t0,
        )
        .await
        .expect("the adopter intent declares");
    assert!(
        store
            .complete_content_intent(
                &tenant,
                "acct-b",
                "adopter",
                &digest.value,
                400,
                "adopter",
                now
            )
            .await
            .expect("the intent completes"),
        "the CAS-confirmed intent resolves"
    );
    let alice = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    let bob = store
        .observe(&tenant, "acct-b")
        .await
        .expect("the ledger reads");
    let pending = store
        .pending_content_intents(&tenant, now)
        .await
        .expect("the pending intents list");
    let digest_key = format!(
        "{}/receipts/{}",
        ledger_key_of(&tenant, "cas"),
        digest.value
    );
    let receipts = receipt_copies(&client, &digest_key).await;
    eprintln!(
        "T9 observed acct-a stored={} acct-b stored={} in_flight={} pending={} receipts={}",
        alice.stored,
        bob.stored,
        bob.in_flight,
        pending.len(),
        receipts
    );
    assert_eq!(
        alice.stored, 400,
        "the legacy charge stays with its account"
    );
    assert_eq!(
        bob.stored, 0,
        "an adopter never charges the legacy bytes to its account"
    );
    assert_eq!(bob.in_flight, 0);
    assert!(pending.is_empty(), "no intent stays pending: {pending:?}");
    assert_eq!(receipts, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// T5: legacy; one adopter dies after declaring; a second adopter
/// adopts live deferring to the standing intent; the dead intent
/// then completes.
#[tokio::test]
async fn t5_dead_adopter_plus_live_adopter_reconciles_once() {
    let Some((client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = run_tenant("t5");
    let limits = the_limits();
    let now = Utc::now();
    let t0 = now - ChronoDuration::seconds(300);
    let expired_lease = t0 + ChronoDuration::seconds(120);

    let (dir, cas) = cas_store("t5");
    let digest = legacy_charge(&client, &store, &tenant, "acct-a", &limits, &cas, 23).await;

    reserve_expiring(
        &store,
        &tenant,
        "acct-a",
        "adopter-dead",
        400,
        &limits,
        expired_lease,
    )
    .await;
    store
        .declare_content(
            &tenant,
            "acct-a",
            "adopter-dead",
            &digest.value,
            400,
            ContentTransition::Adopt,
            expired_lease,
            t0,
        )
        .await
        .expect("the dead adopter intent declares");

    reserve(&store, &tenant, "acct-a", "adopter-live", 400, &limits).await;
    store
        .declare_content(
            &tenant,
            "acct-a",
            "adopter-live",
            &digest.value,
            400,
            ContentTransition::Adopt,
            now + ChronoDuration::seconds(120),
            now,
        )
        .await
        .expect("the live adopter intent declares");
    store
        .adopt_content(
            &tenant,
            "acct-a",
            "adopter-live",
            400,
            "adopter-live",
            &digest.value,
            now,
        )
        .await
        .expect("the live adoption settles deferring");

    assert!(
        store
            .complete_content_intent(
                &tenant,
                "acct-a",
                "adopter-dead",
                &digest.value,
                400,
                "adopter-dead",
                now
            )
            .await
            .expect("the dead intent completes"),
        "the CAS-confirmed intent resolves"
    );
    let after = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    let pending = store
        .pending_content_intents(&tenant, now)
        .await
        .expect("the pending intents list");
    let digest_key = format!(
        "{}/receipts/{}",
        ledger_key_of(&tenant, "cas"),
        digest.value
    );
    let receipts = receipt_copies(&client, &digest_key).await;
    eprintln!(
        "T5 observed stored={} in_flight={} active={} pending={} receipts={}",
        after.stored,
        after.in_flight,
        after.active,
        pending.len(),
        receipts
    );
    assert_eq!(after.stored, 400, "the legacy charge stands exactly once");
    assert_eq!(after.in_flight, 0);
    assert!(pending.is_empty(), "no intent stays pending: {pending:?}");
    assert_eq!(receipts, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// T10 (control): new object; introducer dies after declaring; an
/// adopter of another account adopts live deferring; the dead
/// intent completes.
#[tokio::test]
async fn t10_new_object_live_adopter_defers_then_introducer_completes() {
    let Some((client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = run_tenant("t10");
    let limits = the_limits();
    let now = Utc::now();
    let t0 = now - ChronoDuration::seconds(300);
    let expired_lease = t0 + ChronoDuration::seconds(120);
    let (dir, cas) = cas_store("t10");
    let bytes = vec![26u8; 400];
    let digest = ContentDigest::of_bytes(&bytes);
    cas.put(&bytes).await.expect("the crashed commit landed");
    reserve_expiring(
        &store,
        &tenant,
        "acct-a",
        "introducer",
        400,
        &limits,
        expired_lease,
    )
    .await;
    store
        .declare_content(
            &tenant,
            "acct-a",
            "introducer",
            &digest.value,
            400,
            ContentTransition::Settle,
            expired_lease,
            t0,
        )
        .await
        .expect("the introducer intent declares");
    reserve(&store, &tenant, "acct-b", "adopter", 400, &limits).await;
    store
        .declare_content(
            &tenant,
            "acct-b",
            "adopter",
            &digest.value,
            400,
            ContentTransition::Adopt,
            now + ChronoDuration::seconds(120),
            now,
        )
        .await
        .expect("the adopter intent declares");
    store
        .adopt_content(
            &tenant,
            "acct-b",
            "adopter",
            400,
            "adopter",
            &digest.value,
            now,
        )
        .await
        .expect("the adoption settles deferring");
    assert!(
        store
            .complete_content_intent(
                &tenant,
                "acct-a",
                "introducer",
                &digest.value,
                400,
                "introducer",
                now
            )
            .await
            .expect("the intent completes")
    );
    let alice = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    let bob = store
        .observe(&tenant, "acct-b")
        .await
        .expect("the ledger reads");
    let digest_key = format!(
        "{}/receipts/{}",
        ledger_key_of(&tenant, "cas"),
        digest.value
    );
    let receipts = receipt_copies(&client, &digest_key).await;
    eprintln!(
        "T10 observed acct-a={} acct-b={} receipts={}",
        alice.stored, bob.stored, receipts
    );
    assert_eq!(alice.stored, 400, "the introducer is charged once");
    assert_eq!(bob.stored, 0, "the adopter is never charged");
    assert_eq!(receipts, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// T11: new object; introducer and adopter both declare and die;
/// the reconciler completes the adopter first, then the introducer.
#[tokio::test]
async fn t11_dead_adopter_completing_first_never_steals_the_charge() {
    let Some((client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = run_tenant("t11");
    let limits = the_limits();
    let now = Utc::now();
    let t0 = now - ChronoDuration::seconds(300);
    let expired_lease = t0 + ChronoDuration::seconds(120);
    let (dir, cas) = cas_store("t11");
    let bytes = vec![27u8; 400];
    let digest = ContentDigest::of_bytes(&bytes);
    cas.put(&bytes).await.expect("the crashed commit landed");
    reserve_expiring(
        &store,
        &tenant,
        "acct-a",
        "introducer",
        400,
        &limits,
        expired_lease,
    )
    .await;
    store
        .declare_content(
            &tenant,
            "acct-a",
            "introducer",
            &digest.value,
            400,
            ContentTransition::Settle,
            expired_lease,
            t0,
        )
        .await
        .expect("the introducer intent declares");
    reserve_expiring(
        &store,
        &tenant,
        "acct-b",
        "adopter",
        400,
        &limits,
        expired_lease,
    )
    .await;
    store
        .declare_content(
            &tenant,
            "acct-b",
            "adopter",
            &digest.value,
            400,
            ContentTransition::Adopt,
            expired_lease,
            t0,
        )
        .await
        .expect("the adopter intent declares");
    assert!(
        store
            .complete_content_intent(
                &tenant,
                "acct-b",
                "adopter",
                &digest.value,
                400,
                "adopter",
                now
            )
            .await
            .expect("the adopter intent completes")
    );
    let mid_bob = store
        .observe(&tenant, "acct-b")
        .await
        .expect("the ledger reads");
    let digest_key = format!(
        "{}/receipts/{}",
        ledger_key_of(&tenant, "cas"),
        digest.value
    );
    let mid_receipts = receipt_copies(&client, &digest_key).await;
    assert!(
        store
            .complete_content_intent(
                &tenant,
                "acct-a",
                "introducer",
                &digest.value,
                400,
                "introducer",
                now
            )
            .await
            .expect("the introducer intent completes")
    );
    let alice = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    let bob = store
        .observe(&tenant, "acct-b")
        .await
        .expect("the ledger reads");
    let receipts = receipt_copies(&client, &digest_key).await;
    eprintln!(
        "T11 observed mid acct-b={} receipts={} final acct-a={} acct-b={} receipts={}",
        mid_bob.stored, mid_receipts, alice.stored, bob.stored, receipts
    );
    assert_eq!(
        alice.stored, 400,
        "the charge lands on the introducer, whoever completes first"
    );
    assert_eq!(bob.stored, 0, "the adopter never steals the charge");
    assert_eq!(receipts, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// T8 (AC2): a really new object whose introducer lost the
/// confirmation (died after declaring, CAS commit landed); two
/// concurrent adopters from other accounts adopt at the same time;
/// then the introducer intent completes.
#[tokio::test]
async fn t8_new_object_two_concurrent_adopters_charge_once_to_introducer() {
    let Some((client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = run_tenant("t8");
    let limits = the_limits();
    let now = Utc::now();
    let t0 = now - ChronoDuration::seconds(300);
    let expired_lease = t0 + ChronoDuration::seconds(120);
    let (dir, cas) = cas_store("t8");
    let bytes = vec![28u8; 400];
    let digest = ContentDigest::of_bytes(&bytes);
    cas.put(&bytes).await.expect("the crashed commit landed");
    reserve_expiring(
        &store,
        &tenant,
        "acct-a",
        "introducer",
        400,
        &limits,
        expired_lease,
    )
    .await;
    store
        .declare_content(
            &tenant,
            "acct-a",
            "introducer",
            &digest.value,
            400,
            ContentTransition::Settle,
            expired_lease,
            t0,
        )
        .await
        .expect("the introducer intent declares");
    for (account, ticket) in [("acct-b", "adopter-b"), ("acct-c", "adopter-c")] {
        reserve(&store, &tenant, account, ticket, 400, &limits).await;
        store
            .declare_content(
                &tenant,
                account,
                ticket,
                &digest.value,
                400,
                ContentTransition::Adopt,
                now + ChronoDuration::seconds(120),
                now,
            )
            .await
            .expect("the adopter intent declares");
    }
    let one = store.clone();
    let two = store.clone();
    let (first, second) = tokio::join!(
        one.adopt_content(
            &tenant,
            "acct-b",
            "adopter-b",
            400,
            "adopter-b",
            &digest.value,
            now
        ),
        two.adopt_content(
            &tenant,
            "acct-c",
            "adopter-c",
            400,
            "adopter-c",
            &digest.value,
            now
        ),
    );
    first.expect("the first adoption settles");
    second.expect("the second adoption settles");
    assert!(
        store
            .complete_content_intent(
                &tenant,
                "acct-a",
                "introducer",
                &digest.value,
                400,
                "introducer",
                now
            )
            .await
            .expect("the intent completes")
    );
    let alice = store
        .observe(&tenant, "acct-a")
        .await
        .expect("the ledger reads");
    let bob = store
        .observe(&tenant, "acct-b")
        .await
        .expect("the ledger reads");
    let carol = store
        .observe(&tenant, "acct-c")
        .await
        .expect("the ledger reads");
    let digest_key = format!(
        "{}/receipts/{}",
        ledger_key_of(&tenant, "cas"),
        digest.value
    );
    let receipts = receipt_copies(&client, &digest_key).await;
    eprintln!(
        "T8 observed acct-a={} acct-b={} acct-c={} receipts={}",
        alice.stored, bob.stored, carol.stored, receipts
    );
    assert_eq!(
        alice.stored, 400,
        "a new object is charged once, to its introducer"
    );
    assert_eq!(bob.stored, 0, "concurrent adopters are never charged");
    assert_eq!(carol.stored, 0, "concurrent adopters are never charged");
    assert_eq!(receipts, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// T12 (HSP-586 review, Q3) -- a resumable session declares first as
/// settler; its own earlier CAS commit is there on retry, so the
/// same ticket re-declares as adopter. The re-declaration must
/// rewrite the persisted kind (a different length is an explicit
/// error, never silent), and completing the expired intent after
/// caducity must settle at zero: the legacy charge stands exactly
/// once and no receipt is stolen at charge.
#[tokio::test]
async fn t12_redeclare_with_a_different_transition_updates_the_persisted_kind() {
    let Some((client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let tenant = run_tenant("t12");
    let limits = the_limits();
    let now = Utc::now();
    let t0 = now - ChronoDuration::seconds(300);
    let expired_lease = t0 + ChronoDuration::seconds(120);

    let (dir, cas) = cas_store("t12");
    let digest = legacy_charge(&client, &store, &tenant, "acct-a", &limits, &cas, 31).await;

    // First attempt of the resumable session: declares as settler.
    reserve_expiring(
        &store,
        &tenant,
        "acct-a",
        "session-writer",
        400,
        &limits,
        expired_lease,
    )
    .await;
    store
        .declare_content(
            &tenant,
            "acct-a",
            "session-writer",
            &digest.value,
            400,
            ContentTransition::Settle,
            expired_lease,
            t0,
        )
        .await
        .expect("the first declaration stands as settle");

    // A re-declaration with a different length contradicts the
    // standing intent: explicit error, never silent acceptance.
    let wrong_length = store
        .declare_content(
            &tenant,
            "acct-a",
            "session-writer",
            &digest.value,
            999,
            ContentTransition::Adopt,
            expired_lease,
            t0,
        )
        .await;
    assert!(
        matches!(wrong_length, Err(QuotaGraphError::Corrupt(_))),
        "a different length on redeclare is an explicit error: {wrong_length:?}"
    );

    // The retry finds its own commit already in the CAS and
    // re-declares as adopter on the same ticket: the persisted kind
    // follows, in the same reservation.
    store
        .declare_content(
            &tenant,
            "acct-a",
            "session-writer",
            &digest.value,
            400,
            ContentTransition::Adopt,
            expired_lease,
            t0,
        )
        .await
        .expect("the re-declaration rewrites the kind to adopt");
    // Death after the retry's declaration; the lease caducates.

    assert!(
        store
            .complete_content_intent(
                &tenant,
                "acct-a",
                "session-writer",
                &digest.value,
                400,
                "session-writer",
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
    let pending = store
        .pending_content_intents(&tenant, now)
        .await
        .expect("the pending intents list");
    let digest_key = format!(
        "{}/receipts/{}",
        ledger_key_of(&tenant, "cas"),
        digest.value
    );
    let receipts = receipt_copies(&client, &digest_key).await;
    eprintln!(
        "T12 observed stored={} in_flight={} pending={} receipts={}",
        after.stored,
        after.in_flight,
        pending.len(),
        receipts
    );
    assert_eq!(
        after.stored, 400,
        "the legacy charge stands exactly once under the rewritten kind"
    );
    assert_eq!(after.in_flight, 0, "no reserve stays pending");
    assert!(pending.is_empty(), "no intent stays pending: {pending:?}");
    assert_eq!(receipts, 1, "the receipt is created once, at zero");
    let _ = std::fs::remove_dir_all(&dir);
}

/// T13 (HSP-586 review, Q1) -- a settler declaring in the interleave
/// of an adopter completion that is about to create the receipt at
/// zero. Repeated concurrency (20 rounds, barrier release; there is
/// deliberately no intra-store hook, so this asserts the outcome of
/// the race in every round rather than one scripted interleave):
/// the physical bytes are charged exactly once, to the introducer's
/// account, in every round.
#[tokio::test]
async fn t13_settle_declaring_racing_an_adopter_completion_charges_once_to_introducer() {
    let Some((client, store)) = open_store().await else {
        return;
    };
    let _guard = SERIAL.lock().await;
    let limits = the_limits();
    let now = Utc::now();
    let t0 = now - ChronoDuration::seconds(300);
    let expired_lease = t0 + ChronoDuration::seconds(120);

    for round in 0..20 {
        let tenant = run_tenant(&format!("t13r{round}"));
        let (dir, cas) = cas_store(&format!("t13r{round}"));
        let bytes = vec![32u8; 400];
        let digest = ContentDigest::of_bytes(&bytes);
        cas.put(&bytes).await.expect("the CAS commit landed");

        // The adopter: intent declared as adopt, lease caducated.
        reserve_expiring(
            &store,
            &tenant,
            "acct-b",
            "adopter",
            400,
            &limits,
            expired_lease,
        )
        .await;
        store
            .declare_content(
                &tenant,
                "acct-b",
                "adopter",
                &digest.value,
                400,
                ContentTransition::Adopt,
                expired_lease,
                t0,
            )
            .await
            .expect("the adopter intent declares");
        // The introducer's reservation stands; its declaration races.
        reserve_expiring(
            &store,
            &tenant,
            "acct-a",
            "introducer",
            400,
            &limits,
            expired_lease,
        )
        .await;

        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let settle_store = store.clone();
        let settle_barrier = barrier.clone();
        let settle_digest = digest.value.clone();
        let settle_tenant = tenant.clone();
        let settler = tokio::spawn(async move {
            settle_barrier.wait().await;
            settle_store
                .declare_content(
                    &settle_tenant,
                    "acct-a",
                    "introducer",
                    &settle_digest,
                    400,
                    ContentTransition::Settle,
                    expired_lease,
                    t0,
                )
                .await
                .expect("the introducer intent declares")
        });

        barrier.wait().await;
        // Let the settler's declaration get under way, then complete
        // the adopter concurrently with it.
        tokio::task::yield_now().await;
        assert!(
            store
                .complete_content_intent(
                    &tenant,
                    "acct-b",
                    "adopter",
                    &digest.value,
                    400,
                    "adopter",
                    now,
                )
                .await
                .expect("the adopter intent completes"),
            "round {round}: the adopter intent resolves"
        );
        settler.await.expect("the settler task joins");
        assert!(
            store
                .complete_content_intent(
                    &tenant,
                    "acct-a",
                    "introducer",
                    &digest.value,
                    400,
                    "introducer",
                    now,
                )
                .await
                .expect("the introducer intent completes"),
            "round {round}: the introducer intent resolves"
        );

        let alice = store
            .observe(&tenant, "acct-a")
            .await
            .expect("the ledger reads");
        let bob = store
            .observe(&tenant, "acct-b")
            .await
            .expect("the ledger reads");
        let digest_key = format!(
            "{}/receipts/{}",
            ledger_key_of(&tenant, "cas"),
            digest.value
        );
        let receipts = receipt_copies(&client, &digest_key).await;
        eprintln!(
            "T13 round {round} observed acct-a={} acct-b={} receipts={}",
            alice.stored, bob.stored, receipts
        );
        assert_eq!(
            alice.stored, 400,
            "round {round}: a new object is charged once, to its introducer"
        );
        assert_eq!(
            bob.stored, 0,
            "round {round}: the racing adopter never charges"
        );
        assert_eq!(receipts, 1, "round {round}: exactly one receipt");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
