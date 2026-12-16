//! The restart of the durable audit delivery, over a REAL Dgraph, with TWO
//! accounts.
//!
//! The delivery machine (the outbox over the graph, the dispatcher with its
//! lease and its page budget, the sink) is wired in the composition
//! (`src/profile.rs`). What this suite proves is the promise that made the
//! wiring worth it: **the delivery recovers from a restart without
//! duplicating the effects and without touching the evidence of another
//! account.**
//!
//! # The walk
//!
//! 1. A podman lab of its own: the Zero+Alpha of the graph profile (ACL on),
//!    waited for by its LOGIN, never by `/health` (the login is the gate the
//!    service itself crosses).
//! 2. Two accounts state their facts: the second account's fact is carried
//!    to `delivered` BEFORE the restart -- it is the evidence the recovery
//!    must leave exactly as it is.
//! 3. The first account's fact is claimed mid-flight by a replica that then
//!    DIES: claimed, delivered to the sink, and the mark lost -- the crash
//!    window the at-least-once contract exists for.
//! 4. The alpha is killed (`podman stop`) and relaunched (`podman start`);
//!    the walk waits for the LOGIN again. The rows survive the restart:
//!    that is what durable means.
//! 5. A new replica's worker takes over: the expired lease puts the
//!    mid-flight event back on the market, the page budget carries it in
//!    pages, and the same `event_id` makes the redelivery the SAME event.
//!
//! # What is asserted
//!
//! - The recovered event is `delivered` exactly once: one row in the graph,
//!   one record in the sink, no duplicated logical effect.
//! - The other account's evidence is untouched: same `delivered_at`, no
//!   attempts, no error, and no redelivery into the sink.
//! - The queue is said in numbers (`queue`) and read in pages (`pending`
//!   with its budget) against the real server: the census is never named
//!   whole. The retries number is accredited against a queue whose age
//!   head never failed while a younger event did: the worst attempt count
//!   is the worst waiting event's, not the head's.
//! - The lab is returned at rest: the walk stops what it started, and the
//!   lab's own ownership contract reclaims everything when the run ends --
//!   nothing is left running, nothing outlives the run.
//!
//! # Guard
//!
//! The suite needs podman and the pinned images, and it owns the lab it
//! restarts -- a shared server is never stopped by anyone. It runs only
//! with `HSP472_AUDIT_RESTART_IT=1`; without it the test prints `SKIPPED`
//! and passes vacuously, like every gated suite of the stack. That
//! declaration is mandatory, not decorative: the pipeline runs cargo
//! with `--show-output` so the marker reaches the measured output, and
//! the classifiers (full and selective, HSP-495) record a visible
//! `SKIPPED` as NOT_RUN -- this guarantee is never accredited as PASS
//! unless the walk actually ran.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::Utc;
use hodei_audit::{
    AuditContext, AuditDispatcher, AuditEvent, AuditOutbox, AuditResult, AuditSink as _,
    InMemoryAuditSink,
};
use hodei_graph_client::{GraphClient, GraphClientConfig};
use support::graph_lab::{Lab, podman, start_dgraph};

mod support;

/// The gate of the walk: the suite owns the lab it kills and relaunches.
const GATE: &str = "HSP472_AUDIT_RESTART_IT";

/// How long a killed alpha may take to answer the login again.
const RESTART_LOGIN_TIMEOUT_SECS: u64 = 120;

/// The lease of the replica that dies: short, so the recovery does not wait
/// for it once the alpha is back.
const THE_DEAD_LEASE_SECS: i64 = 2;

/// The run identity: every fact of this walk names it, so a leftover of
/// another run is never confused with this one's.
fn nonce() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos()
        .to_string()
}

/// The client configuration of a lab endpoint: host:port gRPC, WITHOUT a
/// scheme, TLS off, the ACL credentials of the lab. The same shape every
/// stack IT names in `HODEI_GRAPH_IT_ENDPOINT`.
fn the_lab_config(endpoint: &str) -> GraphClientConfig {
    let text = format!(
        "endpoint = \"{endpoint}\"\n\n[tls]\nenabled = false\n\n[credentials]\nuserid = \"groot\"\npassword = \"password\"\n"
    );
    GraphClientConfig::from_toml_str(&text).expect("the lab configuration validates")
}

/// Connects and logs in, waiting until the alpha ANSWERS the login: the
/// login is the gate the service crosses, and the one a restarted alpha
/// reaches last.
async fn a_client_that_logged_in(endpoint: &str, timeout_secs: u64) -> GraphClient {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    loop {
        match GraphClient::connect(the_lab_config(endpoint)).await {
            Ok(mut client) => match client.login().await {
                Ok(()) => return client,
                Err(error) => {
                    if std::time::Instant::now() > deadline {
                        panic!("the alpha at {endpoint} never answered the login: {error}");
                    }
                }
            },
            Err(error) => {
                if std::time::Instant::now() > deadline {
                    panic!("the alpha at {endpoint} never came back: {error}");
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
    }
}

/// The event of one account: who acted, in which account, on what, and how
/// it ended. The tenant is the verified account, as the contract says.
fn the_event(run: &str, account: &str, event_id: &str) -> AuditEvent {
    AuditEvent::new(
        format!("{run}-{event_id}"),
        AuditContext::new(
            format!("hrn:hodei:iam:{account}:User/one"),
            account.to_string(),
            format!("{run}-corr"),
        ),
        Utc::now(),
        "publish",
        format!("{account}/raw/app/one.bin"),
        Some("sha256:00".to_string()),
        AuditResult::Allowed,
    )
}

/// How many rows the graph holds for one event identifier: a duplicated
/// delivery would make this two.
async fn rows_of(client: &GraphClient, event_id: &str) -> usize {
    let response = client
        .execute_dql(&format!(
            "{{ q(func: eq(hodei.catalog.outbox.key, \"{}\")) {{ uid }} }}",
            event_id
        ))
        .await
        .expect("the row census answers");
    response
        .json
        .get("q")
        .and_then(serde_json::Value::as_array)
        .map(|nodes| nodes.len())
        .unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_delivery_recovers_from_a_restart_without_duplicating_or_touching_other_evidence() {
    if std::env::var(GATE).as_deref() != Ok("1") {
        eprintln!(
            "SKIPPED: set {GATE}=1 to run the restart walk on its own podman lab (a shared \
             server is never stopped)"
        );
        return;
    }
    let run = nonce();
    let account_one = format!("hsp472-one-{run}");
    let account_two = format!("hsp472-two-{run}");
    let old_id = format!("{run}-old");
    let one_id = format!("{run}-one");
    let two_id = format!("{run}-two");
    let extra_id = format!("{run}-extra");

    // 1. The lab of its own, waited for by the LOGIN.
    let mut lab = Lab::new("hsp472");
    let dgraph = start_dgraph(&mut lab);
    let endpoint = format!("127.0.0.1:{}", dgraph.grpc_port);
    let client = Arc::new(a_client_that_logged_in(&endpoint, RESTART_LOGIN_TIMEOUT_SECS).await);
    eprintln!("lab up: the alpha at {endpoint} answered the login");

    // The schema: the additive DDL of the catalog store is the one that
    // names the outbox predicates. The open is idempotent: a fresh alpha
    // receives the whole slice, a lived-in one keeps what it has. After the
    // restart the schema is still there -- it lives in the graph.
    let _catalog = hodei_catalog_storage::DgraphCatalogStore::open(
        client.clone(),
        Arc::new(hodei_catalog::AllowAllAuthorizer),
    )
    .await
    .expect("the catalog schema is declared");

    let outbox = Arc::new(hodei_catalog_storage::DgraphAuditOutbox::new(client.clone()));
    let sink = Arc::new(InMemoryAuditSink::new());

    // 2. The two accounts state their facts. The OLD fact is stated FIRST
    //    (its occurred_at heads the age order) and never fails; the young
    //    extra is returned to the market twice (real attempts), so the
    //    queue's retries number and its age head are DIFFERENT events --
    //    the exact shape the retries number has to see through. The pause
    //    keeps the two ages apart beyond the stored millisecond precision:
    //    the age head must be deterministic.
    let event_old = the_event(&run, &account_one, "old");
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let event_one = the_event(&run, &account_one, "one");
    let event_two = the_event(&run, &account_two, "two");
    let event_extra = the_event(&run, &account_one, "extra");
    outbox.put_pending(&event_old).await.expect("the fact is said");
    outbox.put_pending(&event_one).await.expect("the fact is said");
    outbox.put_pending(&event_two).await.expect("the fact is said");
    outbox
        .put_pending(&event_extra)
        .await
        .expect("the fact is said");

    // The young extra fails twice: claim and back to the market, twice.
    let the_struggler = format!("audit-delivery:struggler-{run}");
    for _attempt in 0..2 {
        outbox
            .claim(
                &extra_id,
                &the_struggler,
                Utc::now() + chrono::Duration::seconds(30),
                Utc::now(),
            )
            .await
            .expect("the claim answers")
            .expect("the claim is taken");
        outbox
            .mark_undelivered(&extra_id, &the_struggler, "the sink is down")
            .await
            .expect("the event goes back to the market");
    }
    let extra_before = outbox
        .entry(&extra_id)
        .await
        .expect("the entry answers")
        .expect("the entry");
    assert_eq!(extra_before.attempts, 2, "two real failures are counted");

    // The second account's evidence: delivered BEFORE the restart. This is
    // the trail the recovery must leave exactly as it is.
    let worker_before = format!("audit-delivery:before-{run}");
    outbox
        .claim(&two_id, &worker_before, Utc::now() + chrono::Duration::seconds(30), Utc::now())
        .await
        .expect("the claim answers")
        .expect("the claim is taken");
    sink.record(&event_two).expect("the sink says so");
    outbox
        .mark_delivered(&two_id, &worker_before, Utc::now())
        .await
        .expect("the mark is written");
    let evidence_before = outbox
        .entry(&two_id)
        .await
        .expect("the entry answers")
        .expect("the entry");
    assert_eq!(evidence_before.state, hodei_audit::EntryState::Delivered);

    // 3. The first account's event, claimed mid-flight by a replica that
    //    dies: the sink received it, and the mark was lost with the replica.
    let the_dead = format!("audit-delivery:dies-{run}");
    outbox
        .claim(
            &one_id,
            &the_dead,
            Utc::now() + chrono::Duration::seconds(THE_DEAD_LEASE_SECS),
            Utc::now(),
        )
        .await
        .expect("the claim answers")
        .expect("the claim is taken");
    sink.record(&event_one).expect("the sink says so");

    // 4. The kill and the relaunch. The alpha survives stopped; the rows
    //    survive with it.
    podman(&["stop", "-t", "0", &dgraph.alpha]).expect("the alpha is killed");
    podman(&["start", &dgraph.alpha]).expect("the alpha is relaunched");
    let client_after = Arc::new(a_client_that_logged_in(&endpoint, RESTART_LOGIN_TIMEOUT_SECS).await);
    eprintln!("the alpha answered the login again");
    let outbox = Arc::new(hodei_catalog_storage::DgraphAuditOutbox::new(client_after.clone()));

    // The rows are there, with their state, after the restart.
    let mid = outbox
        .entry(&one_id)
        .await
        .expect("the entry answers")
        .expect("the entry");
    assert_eq!(
        mid.state,
        hodei_audit::EntryState::Claimed,
        "the mid-flight claim survived the restart"
    );

    // 5. The recovery: wait out the dead replica's lease first -- an expired
    //    claim is a waiting event, and the queue says so as a number.
    let lease_until = mid.lease_until.expect("the claim carries its lease");
    let wait = (lease_until - Utc::now()).num_seconds().max(0) + 1;
    tokio::time::sleep(std::time::Duration::from_secs(wait as u64)).await;

    // The queue is said in numbers against the real server: the expired
    // claim and the two pending facts of the first account are all waiting.
    let shape = outbox.queue(Utc::now()).await.expect("the queue answers");
    assert_eq!(
        shape.waiting, 3,
        "the expired claim and the two pending facts wait"
    );
    assert!(
        shape.oldest_waiting_secs.is_some(),
        "a waiting queue has a lag"
    );
    // The retries number is the WORST waiting event, not the age head's
    // count: the old fact never failed (its attempts are 0 and it heads the
    // age order) while the young extra failed twice.
    assert_eq!(
        shape.max_attempts, 2,
        "the retries number sees the worst waiting event, not the head by age"
    );

    // The census is read in PAGES: a budget of one carries one entry, even
    // with three waiting.
    let page = outbox
        .pending(Utc::now(), 1)
        .await
        .expect("the page answers");
    assert_eq!(page.len(), 1, "the page stops at the budget");

    let worker_after = format!("audit-delivery:recovered-{run}");
    let dispatcher =
        AuditDispatcher::new(outbox.clone(), sink.clone())
            .with_lease(std::time::Duration::from_secs(30))
            .with_budget(1);
    for _pass in 0..3 {
        let report = dispatcher
            .dispatch_pending(&worker_after, Utc::now())
            .await
            .expect("the pass answers");
        assert_eq!(
            report.delivered(),
            1,
            "a page of one carries one event: {:?}",
            report
        );
    }

    // The queue drained without ever being listed whole.
    let drained = outbox.queue(Utc::now()).await.expect("the queue answers");
    assert_eq!(drained.waiting, 0, "the recovery drained the queue");
    assert_eq!(
        drained.max_attempts, 0,
        "an empty queue has no retries to name"
    );

    // The recovered event: delivered exactly ONCE. One row in the graph...
    assert_eq!(rows_of(&client_after, &one_id).await, 1);
    let recovered = outbox
        .entry(&one_id)
        .await
        .expect("the entry answers")
        .expect("the entry");
    assert_eq!(recovered.state, hodei_audit::EntryState::Delivered);
    // ...and one record in the sink: the redelivery carried the SAME
    // event_id, and the sink did not count it twice.
    assert_eq!(
        sink.events()
            .iter()
            .filter(|event| event.event_id == one_id)
            .count(),
        1,
        "the redelivery of the same event is one logical effect"
    );

    // The other account's evidence is exactly as it was: same delivered_at,
    // no attempts, no error, no redelivery into the sink, and still one row.
    assert_eq!(rows_of(&client_after, &two_id).await, 1);
    let evidence_after = outbox
        .entry(&two_id)
        .await
        .expect("the entry answers")
        .expect("the entry");
    assert_eq!(evidence_after.state, hodei_audit::EntryState::Delivered);
    assert_eq!(
        evidence_after.delivered_at, evidence_before.delivered_at,
        "the recovery did not touch the other account's delivery moment"
    );
    assert_eq!(evidence_after.attempts, 0);
    assert!(evidence_after.last_error.is_none());
    assert_eq!(
        evidence_after.lease_owner, evidence_before.lease_owner,
        "the evidence keeps its own history"
    );
    assert_eq!(
        sink.events()
            .iter()
            .filter(|event| event.event_id == two_id)
            .count(),
        1,
        "the recovery did not redeliver another account's evidence"
    );

    // The old and the extra events of the first account: carried by the
    // pages too, and the extra keeps its failure history.
    let old = outbox
        .entry(&old_id)
        .await
        .expect("the entry answers")
        .expect("the entry");
    assert_eq!(old.state, hodei_audit::EntryState::Delivered);
    let extra = outbox
        .entry(&extra_id)
        .await
        .expect("the entry answers")
        .expect("the entry");
    assert_eq!(extra.state, hodei_audit::EntryState::Delivered);
    assert_eq!(
        extra.attempts, 2,
        "the delivery does not rewrite the fact's history"
    );

    // The lab is returned at rest: what the walk started is stopped before
    // the lab's ownership contract reclaims it. The alpha survives stopped
    // (`podman ps -a` + `podman start`) -- which is exactly how the walk
    // relaunched it -- and nothing of this run is left running.
    podman(&["stop", "-t", "0", &dgraph.alpha]).expect("the alpha rests");
    let zero = format!("{}-zero-{}", lab.prefix, lab.suffix);
    podman(&["stop", "-t", "0", &zero]).expect("the zero rests");
    eprintln!("the lab is at rest: hsp472 walk finished for run {run}");
}
