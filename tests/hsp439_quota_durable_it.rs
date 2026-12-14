//! The durable quota of a deployment: ONE authority for the stored bytes,
//! shared by every replica and alive across a restart.
//!
//! Gated on HODEI_GRAPH_IT_ENDPOINT like every IT of the stack, and
//! SERIALIZED: the tests share one authority.
//!
//! What it proves, against the real engine and through the **production
//! wiring** (the gate of the deployment, not the store underneath):
//!
//! - **Two instances that share the authority** (AC1): the replicas of a
//!   deployment admit against the SAME state, so two uploads that
//!   together overrun the quota cannot both be admitted — one is, and the
//!   other is refused. The race is forced with a DETERMINISTIC BARRIER:
//!   both instances decide at the same instant.
//! - **A restart** (AC1): the counters live in the authority, so an
//!   instance that is born again (a new gate, a new connection, the
//!   process of another replica) reads the same stored bytes. A ledger
//!   that lives in memory would read zeros here.
//! - **Cancellation and reconciliation** (AC1): an upload that is
//!   cancelled gives its room back and is counted nowhere; a
//!   consumption that is driven twice counts once; the reconciler does
//!   not touch what already landed.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use hodei_artifacts_api::quota::{QuotaAdmission, QuotaGate, QuotaLimits, QuotaRefusal};
use hodei_artifacts_api::quota_dgraph::{DgraphQuotaAuthority, DgraphQuotaStore};
use hodei_graph_client::{GraphClient, GraphClientConfig, Tenant};
use kernel::application::ports::clock::Clock;

/// The journal persists one quota identity across both warm and cold resumes.
/// Both registries use the protocol TTL, not the request lease default.
#[tokio::test]
async fn journaled_resumes_share_one_reservation_until_finish_and_expiry() {
    use hodei_artifacts_api::oci::session_journal::{DgraphJournal, SessionJournal};
    use hodei_artifacts_api::oci::uploads::{Advance, UploadRegistry};
    use hodei_evidence::ContentDigest;
    use hodei_hub::blob::{BlobStore, CommitExpectation, FileBlobStore};
    use std::time::Duration;

    let _serial = SERIAL.lock().await;
    let Some(client) = fresh_client().await else {
        return;
    };
    let base = chrono::DateTime::parse_from_rfc3339("2020-02-01T00:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let clock = Arc::new(ControlledClock(std::sync::Mutex::new(base)));
    let tenant = run_tenant("session-identity");
    let limits = the_limits();
    let first_authority = Arc::new(
        DgraphQuotaAuthority::new(
            Arc::new(DgraphQuotaStore::open(client.clone()).await.unwrap()),
            tenant.clone(),
            limits.clone(),
        )
        .with_clock(clock.clone()),
    );
    let second_authority = Arc::new(
        DgraphQuotaAuthority::new(
            Arc::new(DgraphQuotaStore::open(client.clone()).await.unwrap()),
            tenant.clone(),
            limits.clone(),
        )
        .with_clock(clock.clone()),
    );
    let first_gate = QuotaGate::durable(limits.clone(), first_authority);
    let second_gate = QuotaGate::durable(limits, second_authority.clone());
    let first_journal: Arc<dyn SessionJournal> = Arc::new(
        DgraphJournal::open(client.clone(), tenant.as_str())
            .await
            .unwrap(),
    );
    let second_journal: Arc<dyn SessionJournal> =
        Arc::new(DgraphJournal::open(client, tenant.as_str()).await.unwrap());
    let ttl = Duration::from_secs(600);
    let first =
        UploadRegistry::with_journal(ttl, 8, first_journal.clone()).with_clock(clock.clone());
    let second =
        UploadRegistry::with_journal(ttl, 8, second_journal.clone()).with_clock(clock.clone());
    let root = tempfile::tempdir().unwrap();
    let store = FileBlobStore::new(root.path()).unwrap();
    let content = b"one durable reservation across replicas";
    let offset = content.len() as u64;
    let digest = ContentDigest::of_bytes(content);
    let shared = first
        .open(
            "acme",
            "releases",
            store.begin().await.unwrap(),
            first_gate.begin("acme", None).await.unwrap(),
        )
        .await
        .unwrap();
    let id = shared.lock().await.the_id().to_owned();
    drop(shared);
    let binding = first_journal
        .quota_ticket(&id)
        .await
        .unwrap()
        .expect("the quota identity is durable");
    {
        let shared = first
            .find_or_resume("acme", "releases", &id, &store, &first_gate)
            .await
            .unwrap()
            .unwrap();
        let mut session = shared.lock().await;
        let (writer, ticket) = session.the_writer_and_ticket().unwrap();
        ticket.admit(offset).await.unwrap();
        writer.append(content).await.unwrap();
        writer.flush_durable().await.unwrap();
        let Advance::Admitted(version) = first
            .advance(&id, session.the_journal_version(), offset)
            .await
        else {
            panic!("the first offset must advance");
        };
        session.set_journal_version(version);
        session.touch();
        session.release_writer_when_possible();
    }
    clock.set(base + chrono::Duration::seconds(400));
    {
        let shared = first
            .find_or_resume("acme", "releases", &id, &store, &first_gate)
            .await
            .unwrap()
            .unwrap();
        let mut session = shared.lock().await;
        // Flushing can take time after the last body pin or warm resume.
        // The accepted advance must cover the journal's later idle deadline.
        clock.set(base + chrono::Duration::seconds(650));
        let Advance::Admitted(version) = first
            .advance(&id, session.the_journal_version(), offset)
            .await
        else {
            panic!("accepted activity must refresh the journal");
        };
        session.set_journal_version(version);
        session.touch();
        session.release_writer_when_possible();
    }
    first.remove(&id);
    let usage = second_gate.durable_usage("acme").await.unwrap().unwrap();
    assert_eq!((usage.in_flight_bytes, usage.active_uploads), (offset, 1));
    clock.set(base + chrono::Duration::seconds(1100));
    {
        let shared = second
            .find_or_resume("acme", "releases", &id, &store, &second_gate)
            .await
            .unwrap()
            .unwrap();
        let mut session = shared.lock().await;
        let usage = first_gate.durable_usage("acme").await.unwrap().unwrap();
        assert_eq!((usage.in_flight_bytes, usage.active_uploads), (offset, 1));
        assert_eq!(
            second_journal.quota_ticket(&id).await.unwrap().as_deref(),
            Some(binding.as_str())
        );
        session
            .the_writer()
            .unwrap()
            .commit(CommitExpectation {
                digest: digest.clone(),
                length: offset,
            })
            .await
            .unwrap();
        session.settle(offset).await.unwrap();
    }
    second.close(&id).await.unwrap();
    second.close(&id).await.unwrap();
    store.verify(&digest).await.unwrap();
    let usage = first_gate.durable_usage("acme").await.unwrap().unwrap();
    assert_eq!(
        (
            usage.stored_bytes,
            usage.in_flight_bytes,
            usage.active_uploads
        ),
        (offset, 0, 0)
    );

    let short = UploadRegistry::with_journal(Duration::from_secs(30), 8, second_journal)
        .with_clock(clock.clone());
    let shared = short
        .open(
            "abandoned",
            "releases",
            store.begin().await.unwrap(),
            second_gate.begin("abandoned", Some(700)).await.unwrap(),
        )
        .await
        .unwrap();
    let abandoned_id = shared.lock().await.the_id().to_owned();
    drop(shared);
    short.remove(&abandoned_id);
    clock.set(base + chrono::Duration::seconds(1131));
    second_authority.reconcile().await.unwrap();
    // The second pass is a no-op: the reservation was already given back
    // once, and re-reconciling the same abandonment must not release it
    // again (a double release would answer 1 here).
    assert_eq!(second_authority.reconcile().await.unwrap(), 0);
    let usage = first_gate
        .durable_usage("abandoned")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            usage.stored_bytes,
            usage.in_flight_bytes,
            usage.active_uploads
        ),
        (0, 0, 0)
    );
    short.sweep(&store).await.unwrap();
}

struct ControlledClock(std::sync::Mutex<chrono::DateTime<chrono::Utc>>);

impl ControlledClock {
    fn set(&self, moment: chrono::DateTime<chrono::Utc>) {
        *self.0.lock().expect("the test clock is not poisoned") = moment;
    }
}

impl Clock for ControlledClock {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        *self.0.lock().expect("the test clock is not poisoned")
    }
}

/// The limits of the scenarios: one thousand bytes, no concurrency gate
/// unless a test says otherwise.
fn the_limits() -> QuotaLimits {
    QuotaLimits {
        max_stored_bytes_per_account: Some(1000),
        max_concurrent_uploads_per_account: None,
        retry_after_secs: 7,
    }
}

/// The env configuration of the stack ITs, exactly as the other ITs read
/// it.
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

/// A fresh connection to the shared authority.
async fn fresh_client() -> Option<Arc<GraphClient>> {
    let Some(config) = config_from_env() else {
        eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set");
        return None;
    };
    let mut last = String::new();
    for attempt in 1..=3 {
        let mut client = match GraphClient::connect(config.clone()).await {
            Ok(client) => client,
            Err(error) => {
                last = error.to_string();
                tokio::time::sleep(std::time::Duration::from_millis(250 * attempt as u64)).await;
                continue;
            }
        };
        match client.login().await {
            Ok(()) => return Some(Arc::new(client)),
            Err(error) => {
                last = error.to_string();
                tokio::time::sleep(std::time::Duration::from_millis(250 * attempt as u64)).await;
            }
        }
    }
    panic!("Dgraph did not open after 3 attempts: {last}");
}

/// The run scope: a tenant unique to this invocation, so the shared
/// authority never mixes two runs or two tests.
fn run_tenant(tag: &str) -> Tenant {
    static RUN: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock moves")
        .as_nanos() as u64;
    let name = format!(
        "hsp439-{tag}-{}-{}",
        nanos,
        RUN.fetch_add(1, Ordering::SeqCst)
    );
    Tenant::new(&name).expect("the run tenant is valid")
}

/// One instance of the deployment with a lease of its own: the gate over
/// the shared authority, and the authority to reconcile it.
async fn an_instance_with_a_lease(
    client: &Arc<GraphClient>,
    tenant: &Tenant,
    limits: QuotaLimits,
    lease_secs: i64,
) -> (QuotaGate, Arc<DgraphQuotaAuthority>) {
    let store = DgraphQuotaStore::open(client.clone())
        .await
        .expect("the quota store opens on the validated schema");
    let authority = Arc::new(
        DgraphQuotaAuthority::new(Arc::new(store), tenant.clone(), limits.clone())
            .with_lease_secs(lease_secs),
    );
    let gate = QuotaGate::durable(limits, Arc::clone(&authority) as Arc<_>);
    (gate, authority)
}

/// One instance of the deployment: its gate over the shared authority.
///
/// Two calls are two instances: the same authority, two gates, and the
/// state they decide against is the authority's and not the process's.
async fn an_instance(client: &Arc<GraphClient>, tenant: &Tenant, limits: QuotaLimits) -> QuotaGate {
    let store = DgraphQuotaStore::open(client.clone())
        .await
        .expect("the quota store opens on the validated schema");
    let authority = DgraphQuotaAuthority::new(Arc::new(store), tenant.clone(), limits.clone());
    QuotaGate::durable(limits, Arc::new(authority))
}

/// The stored bytes the authority holds for an account.
async fn the_stored_bytes(gate: &QuotaGate, account: &str) -> u64 {
    gate.durable_usage(account)
        .await
        .expect("the authority answers")
        .expect("the deployment has an authority")
        .stored_bytes
}

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// AC1 — two instances of the deployment that share the authority admit
/// against the same state: two uploads that together overrun the quota
/// cannot both be admitted.
///
/// The barrier makes the race real: both instances decide at the same
/// instant, and the authority arbitrates. The verdict does not depend
/// on who wins: ONE is admitted and the other is refused.
#[tokio::test]
async fn two_instances_that_share_the_authority_do_not_both_admit() {
    let _serial = SERIAL.lock().await;
    let Some(client) = fresh_client().await else {
        return;
    };
    let tenant = run_tenant("two-instances");
    let limits = the_limits();
    let account = "acme";
    // Two instances: two gates over the same authority.
    let first = an_instance(&client, &tenant, limits.clone()).await;
    let second = an_instance(&client, &tenant, limits.clone()).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));

    let decide = |gate: QuotaGate, barrier: Arc<tokio::sync::Barrier>| {
        let account = account.to_string();
        async move {
            let barrier = Arc::clone(&barrier);
            tokio::spawn(async move {
                barrier.wait().await;
                gate.begin(&account, Some(600)).await
            })
            .await
            .expect("the admission finishes")
        }
    };
    let left = decide(first.clone(), Arc::clone(&barrier));
    let right = decide(second.clone(), Arc::clone(&barrier));
    let (left, right) = tokio::join!(left, right);

    let admitted = usize::from(left.is_ok()) + usize::from(right.is_ok());
    assert_eq!(
        admitted, 1,
        "exactly one of the two instances may admit: {left:?} / {right:?}"
    );
    let refused = [&left, &right]
        .iter()
        .filter_map(|outcome| outcome.as_ref().err())
        .collect::<Vec<_>>();
    assert!(
        refused.iter().all(|admission| matches!(
            admission,
            QuotaAdmission::Refused(QuotaRefusal::StorageOver { .. })
        )),
        "the loser is refused by the stored limit: {refused:?}"
    );
    // The refused one holds nothing: there is ONE reservation in the
    // authority, the one of the admitted upload. A refusal writes
    // nothing, so the loser never reserved.
    assert_eq!(
        the_stored_bytes(&first, account).await,
        0,
        "the refused upload stored nothing"
    );
    assert_eq!(
        first
            .durable_usage(account)
            .await
            .unwrap()
            .unwrap()
            .in_flight_bytes,
        600,
        "only the admitted upload holds the room"
    );
}

/// AC1 — a restart does not reset the counters: the authority holds them,
/// and an instance born again reads the same stored bytes.
#[tokio::test]
async fn a_restart_reads_the_same_stored_bytes() {
    let _serial = SERIAL.lock().await;
    let Some(client) = fresh_client().await else {
        return;
    };
    let tenant = run_tenant("restart");
    let limits = the_limits();
    let account = "acme";

    // The first instance admits and lands an upload of 400 bytes.
    let before = an_instance(&client, &tenant, limits.clone()).await;
    let mut ticket = before
        .begin(account, Some(400))
        .await
        .expect("400 fits in 1000");
    ticket
        .settle(400)
        .await
        .expect("the authority consumes the reservation");
    assert_eq!(the_stored_bytes(&before, account).await, 400);

    // The instance dies and another is born: a new connection, a new
    // gate, the same authority.
    let after_client = fresh_client().await.expect("the authority answers again");
    let after = an_instance(&after_client, &tenant, limits.clone()).await;
    assert_eq!(
        the_stored_bytes(&after, account).await,
        400,
        "a restart does not forget what the account stored"
    );
    // And the restarted instance decides against the same state: the
    // room that is left is the room that is left.
    let refused = after
        .begin(account, Some(700))
        .await
        .expect_err("400 + 700 does not fit in 1000");
    assert!(matches!(
        refused,
        QuotaAdmission::Refused(QuotaRefusal::StorageOver { .. })
    ));
    let mut landing = after
        .begin(account, Some(600))
        .await
        .expect("400 + 600 fits");
    landing
        .settle(600)
        .await
        .expect("the authority consumes the reservation");
    assert_eq!(the_stored_bytes(&after, account).await, 1000);
}

/// AC1 — a cancelled upload gives its room back and is counted nowhere.
#[tokio::test]
async fn a_cancelled_upload_holds_nothing_and_counts_nowhere() {
    let _serial = SERIAL.lock().await;
    let Some(client) = fresh_client().await else {
        return;
    };
    let tenant = run_tenant("cancellation");
    let limits = the_limits();
    let account = "acme";
    let gate = an_instance(&client, &tenant, limits.clone()).await;

    // The cancellation: an upload that is admitted and then dropped
    // (the client hangs up, the server aborts) holds nothing.
    {
        let mut ticket = gate.begin(account, Some(900)).await.expect("900 fits");
        ticket.admit(900).await.expect("900 still fits");
        // The ticket dies here: the reservation comes back.
    }
    // The release of an abandoned ticket is asynchronous (a destructor
    // cannot wait), so the room is waited for, not assumed.
    wait_for_the_room_to_come_back(&gate, account).await;
    assert_eq!(
        the_stored_bytes(&gate, account).await,
        0,
        "a cancelled upload stored nothing"
    );
    assert_eq!(
        gate.durable_usage(account)
            .await
            .unwrap()
            .unwrap()
            .in_flight_bytes,
        0,
        "a cancelled upload holds no room"
    );

    // The landing: 300 bytes are admitted and consumed, and a second
    // upload of the same size is refused by the room that is left.
    let mut ticket = gate.begin(account, Some(300)).await.expect("300 fits");
    ticket.settle(300).await.expect("the authority consumes");
    assert_eq!(the_stored_bytes(&gate, account).await, 300);
    let refused = gate.begin(account, Some(800)).await;
    assert!(
        matches!(refused, Err(QuotaAdmission::Refused(_))),
        "the account has 700 bytes of room left: {refused:?}"
    );
    assert_eq!(
        the_stored_bytes(&gate, account).await,
        300,
        "a refused upload does not change what the account stored"
    );
}

/// AC1 — the reconciler gives back what a worker that died left behind,
/// and it does not touch what already landed.
#[tokio::test]
async fn the_reconciler_releases_what_a_dead_worker_left_and_nothing_else() {
    let _serial = SERIAL.lock().await;
    let Some(client) = fresh_client().await else {
        return;
    };
    let tenant = run_tenant("reconciliation");
    let limits = the_limits();
    let account = "acme";
    // A lease of one second: the reservation of a worker that died is
    // released when the lease dies, and not before.
    let (gate, authority) = an_instance_with_a_lease(&client, &tenant, limits.clone(), 1).await;

    // The worker that dies: it admitted an upload and never said a word
    // again. The ticket is ALIVE here on purpose: a worker that dies
    // does not run its destructor, so the only thing that can give the
    // room back is the lease that dies with it.
    let mut dead_worker = gate.begin(account, Some(700)).await.expect("700 fits");
    dead_worker.admit(700).await.expect("700 still fits");
    // While the lease lives, the room is still somebody's.
    assert_eq!(
        gate.durable_usage(account)
            .await
            .unwrap()
            .unwrap()
            .in_flight_bytes,
        700,
        "the room is held while the lease lives"
    );

    // The lease dies and the reconciler takes the room back.
    tokio::time::sleep(std::time::Duration::from_millis(1_200)).await;
    let released = authority.reconcile().await.expect("the reconciler answers");
    assert!(released >= 1, "the dead worker's reservation is released");
    assert_eq!(
        gate.durable_usage(account)
            .await
            .unwrap()
            .unwrap()
            .in_flight_bytes,
        0,
        "the room of the dead worker comes back"
    );

    // What landed is NOT touched by the reconciler.
    drop(dead_worker);
    let mut ticket = gate.begin(account, Some(300)).await.expect("300 fits");
    ticket.settle(300).await.expect("the authority consumes");
    tokio::time::sleep(std::time::Duration::from_millis(1_200)).await;
    authority.reconcile().await.expect("the reconciler answers");
    assert_eq!(
        the_stored_bytes(&gate, account).await,
        300,
        "the reconciler does not un-count what landed"
    );
}

/// Waits, bounded, for the room of an abandoned reservation to come back.
async fn wait_for_the_room_to_come_back(gate: &QuotaGate, account: &str) {
    for _ in 0..50 {
        let in_flight = gate
            .durable_usage(account)
            .await
            .expect("the authority answers")
            .expect("the deployment has an authority")
            .in_flight_bytes;
        if in_flight == 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the room of the cancelled upload never came back");
}

#[tokio::test]
async fn stale_revision_is_redecided_without_cross_account_effects() {
    let _serial = SERIAL.lock().await;
    let Some(client) = fresh_client().await else {
        return;
    };
    let store = DgraphQuotaStore::open(client).await.unwrap();
    let tenant = run_tenant("stale-isolation");
    let limits = the_limits();
    let stale = store.observe(&tenant, "one").await.unwrap();
    let until = chrono::Utc::now() + chrono::Duration::minutes(2);
    store
        .reserve(
            &tenant,
            "one",
            "first",
            &stale,
            Some(600),
            &limits,
            "first",
            until,
        )
        .await
        .unwrap();
    let refused = store
        .reserve(
            &tenant,
            "one",
            "second",
            &stale,
            Some(600),
            &limits,
            "second",
            until,
        )
        .await;
    assert!(matches!(
        refused,
        Err(hodei_artifacts_api::quota_dgraph::QuotaFailure::Refusal(
            QuotaRefusal::StorageOver { .. }
        ))
    ));
    let untouched = store.observe(&tenant, "two").await.unwrap();
    assert_eq!(
        (
            untouched.stored,
            untouched.in_flight,
            untouched.active,
            untouched.revision
        ),
        (0, 0, 0, 0)
    );
    store
        .reserve(
            &tenant,
            "two",
            "first",
            &untouched,
            Some(600),
            &limits,
            "first",
            until,
        )
        .await
        .unwrap();
    let now = chrono::Utc::now();
    let first = store
        .consume(&tenant, "one", "first", 600, "receipt", now)
        .await
        .unwrap();
    let replay = store
        .consume(&tenant, "one", "first", 600, "receipt", now)
        .await
        .unwrap();
    assert!(!first.replayed && replay.replayed);
    let one = store.observe(&tenant, "one").await.unwrap();
    let two = store.observe(&tenant, "two").await.unwrap();
    assert_eq!((one.stored, one.in_flight, one.active), (600, 0, 0));
    assert_eq!((two.stored, two.in_flight, two.active), (0, 600, 1));
}

/// Fully reserved activity renews without shrinking the ticket. Another
/// instance reconciles against the same controlled timeline, without sleeps.
#[tokio::test]
async fn unchanged_reservations_renew_and_abandonment_expires_once() {
    let _serial = SERIAL.lock().await;
    let Some(client) = fresh_client().await else {
        return;
    };
    let base = chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let clock = Arc::new(ControlledClock(std::sync::Mutex::new(base)));
    let tenant = run_tenant("renewal-clock");
    let limits = the_limits();
    let first_store = Arc::new(DgraphQuotaStore::open(client.clone()).await.unwrap());
    let second_store = Arc::new(DgraphQuotaStore::open(client).await.unwrap());
    let first_authority = Arc::new(
        DgraphQuotaAuthority::new(first_store, tenant.clone(), limits.clone())
            .with_clock(clock.clone()),
    );
    let second_authority = Arc::new(
        DgraphQuotaAuthority::new(second_store, tenant, limits.clone()).with_clock(clock.clone()),
    );
    let first = QuotaGate::durable(limits.clone(), first_authority);
    let second = QuotaGate::durable(limits, second_authority.clone());

    let mut active = first.begin("active", Some(1000)).await.unwrap();
    clock.set(base + chrono::Duration::seconds(299));
    active
        .admit(100)
        .await
        .expect("accepted partial activity renews the declared reservation");
    clock.set(base + chrono::Duration::seconds(301));
    second_authority.reconcile().await.unwrap();
    let usage = second.durable_usage("active").await.unwrap().unwrap();
    assert_eq!((usage.in_flight_bytes, usage.active_uploads), (1000, 1));
    active
        .admit(1000)
        .await
        .expect("the same total also renews");
    clock.set(base + chrono::Duration::seconds(600));
    active
        .settle(1000)
        .await
        .expect("finish after the original lease, inside the renewed lease");
    let usage = second.durable_usage("active").await.unwrap().unwrap();
    assert_eq!(
        (
            usage.stored_bytes,
            usage.in_flight_bytes,
            usage.active_uploads
        ),
        (1000, 0, 0)
    );

    let mut abandoned = first.begin("abandoned", Some(700)).await.unwrap();
    clock.set(base + chrono::Duration::seconds(899));
    abandoned
        .admit(0)
        .await
        .expect("zero-byte activity renews without shrinking");
    clock.set(base + chrono::Duration::seconds(901));
    second_authority.reconcile().await.unwrap();
    let usage = second.durable_usage("abandoned").await.unwrap().unwrap();
    assert_eq!((usage.in_flight_bytes, usage.active_uploads), (700, 1));
    clock.set(base + chrono::Duration::seconds(1199));
    second_authority.reconcile().await.unwrap();
    let usage = second.durable_usage("abandoned").await.unwrap().unwrap();
    assert_eq!((usage.in_flight_bytes, usage.active_uploads), (0, 0));
    second_authority.reconcile().await.unwrap();
    abandoned.release().await.unwrap();
    let usage = second.durable_usage("abandoned").await.unwrap().unwrap();
    assert_eq!(
        (
            usage.stored_bytes,
            usage.in_flight_bytes,
            usage.active_uploads
        ),
        (0, 0, 0)
    );
}
