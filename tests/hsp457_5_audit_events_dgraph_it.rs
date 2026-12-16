//! The durable history read over a REAL Dgraph: the stated history of
//! one account, paged by cursor, with the real delivery state of each
//! entry and no foreign entry in any page.
//!
//! The walk states facts of two accounts through the durable outbox
//! (one delivered, one claimed, the rest pending), reads the history
//! of the first account through the same port the HTTP surface reads,
//! and asserts the isolation, the states and the continuation against
//! the graph. The HTTP projection over the in-memory store with the
//! same rules is `hsp457_5_audit_events`.
//!
//! # Guard
//!
//! Three ways to run, in precedence order:
//!
//! 1. External Dgraph: `HODEI_GRAPH_IT_ENDPOINT` is set (the house gate of
//!    `scripts/dgraph-it-gate.sh`). Each walk gets its OWN ACL namespace
//!    through `support::graph_profile::GraphTenant` (galaxy guardian from
//!    `HODEI_GRAPH_IT_USER`/`HODEI_GRAPH_IT_PASSWORD`, alpha admin at
//!    `HODEI_GRAPH_IT_ADMIN`), deleted on drop, so the global queue count
//!    the first walk asserts is exact within its namespace -- exactly as
//!    on a fresh podman lab. Nothing else of the shared alpha is touched.
//! 2. Own podman lab: `HSP4575_AUDIT_EVENTS_IT=1` and no endpoint. The
//!    suite starts its own pinned Dgraph and stops it at rest, as before.
//! 3. Neither: each test prints `SKIPPED`/`NOT_RUN` and passes asserting
//!    nothing; with `HODEI_REQUIRE_IT=1` it fails instead, because a
//!    demanded skip would be a false green.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use hodei_audit::outbox::HistoryCursor;
use hodei_audit::{AuditContext, AuditEvent, AuditOutbox, AuditResult, EntryState};
use hodei_graph_client::{GraphClient, GraphClientConfig};
use support::graph_lab::{Dgraph, Lab, podman, start_dgraph};
use support::graph_profile::{self, GraphTenant};

mod support;

/// The podman gate of the walk: with it (and no endpoint) the suite
/// owns the lab it starts.
const GATE: &str = "HSP4575_AUDIT_EVENTS_IT";

const LOGIN_TIMEOUT_SECS: u64 = 120;

fn nonce() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos()
        .to_string()
}

fn the_lab_config(endpoint: &str) -> GraphClientConfig {
    let text = format!(
        "endpoint = \"{endpoint}\"\n\n[tls]\nenabled = false\n\n[credentials]\nuserid = \"groot\"\npassword = \"password\"\n"
    );
    GraphClientConfig::from_toml_str(&text).expect("the lab configuration validates")
}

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
                    panic!("the alpha at {endpoint} never came up: {error}");
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
    }
}

/// The lab one walk runs against: an external tenant namespace, or the
/// suite's own podman Dgraph. Kept alive for the whole walk so the
/// namespace is deleted only after the last read (endpoint mode) and the
/// podman containers rest before the ownership contract reclaims them
/// (podman mode).
struct WalkLab {
    client: Arc<GraphClient>,
    tenant: Option<GraphTenant>,
    podman: Option<(Lab, Dgraph)>,
}

impl WalkLab {
    /// Open the lab for one walk, or `None` when neither way is armed:
    /// the honest skip, which `HODEI_REQUIRE_IT=1` turns into a failure.
    async fn open(podman_prefix: &str, what: &str) -> Option<Self> {
        if graph_profile::endpoint().is_some() {
            let tenant = GraphTenant::create();
            let client = tenant.client().await;
            eprintln!(
                "external lab up: namespace {} at {} answered the login",
                tenant.namespace, tenant.endpoint
            );
            return Some(Self {
                client,
                tenant: Some(tenant),
                podman: None,
            });
        }
        if std::env::var(GATE).as_deref() == Ok("1") {
            let mut lab = Lab::new(podman_prefix);
            let dgraph = start_dgraph(&mut lab);
            let endpoint = format!("127.0.0.1:{}", dgraph.grpc_port);
            let client = Arc::new(a_client_that_logged_in(&endpoint, LOGIN_TIMEOUT_SECS).await);
            eprintln!("lab up: the alpha at {endpoint} answered the login");
            return Some(Self {
                client,
                tenant: None,
                podman: Some((lab, dgraph)),
            });
        }
        graph_profile::require_it_or_skip();
        eprintln!(
            "SKIPPED/NOT_RUN: set HODEI_GRAPH_IT_ENDPOINT for the external lab or \
             {GATE}=1 for {what} on its own podman lab; {what} did not run"
        );
        None
    }

    /// The catalog schema of this lab. On an external tenant the house
    /// harness retries the transient `Unavailable` of the reindexing
    /// window; on the fresh podman lab the open answers directly.
    async fn catalog_store(&self) -> hodei_catalog_storage::DgraphCatalogStore {
        match &self.tenant {
            Some(tenant) => tenant.catalog_store().await,
            None => hodei_catalog_storage::DgraphCatalogStore::open(
                self.client.clone(),
                Arc::new(hodei_catalog::AllowAllAuthorizer),
            )
            .await
            .expect("the catalog schema is declared"),
        }
    }

    /// Podman mode stops what it started; endpoint mode deletes its
    /// namespace when this lab drops at the end of the walk.
    fn rest(&self) {
        if let Some((lab, dgraph)) = &self.podman {
            podman(&["stop", "-t", "0", &dgraph.alpha]).expect("the alpha rests");
            let zero = format!("{}-zero-{}", lab.prefix, lab.suffix);
            podman(&["stop", "-t", "0", &zero]).expect("the zero rests");
        }
    }
}

fn the_event(run: &str, account: &str, name: &str) -> AuditEvent {
    AuditEvent::new(
        format!("{run}-{name}"),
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_durable_history_pages_one_accounts_states_without_the_other() {
    let Some(lab) = WalkLab::open("hsp4575", "the durable history walk").await else {
        return;
    };
    let run = nonce();
    let account_one = format!("hsp4575-one-{run}");
    let account_two = format!("hsp4575-two-{run}");
    let client = lab.client.clone();

    // The schema: the catalog store's additive DDL names the outbox
    // predicates, tenant included and indexed.
    let _catalog = lab.catalog_store().await;

    let outbox = hodei_catalog_storage::DgraphAuditOutbox::new(client.clone());

    let delivered = the_event(&run, &account_one, "delivered");
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let claimed = the_event(&run, &account_one, "claimed");
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let pending = the_event(&run, &account_one, "pending");
    let foreign = the_event(&run, &account_two, "foreign");
    for event in [&delivered, &claimed, &pending, &foreign] {
        outbox.put_pending(event).await.expect("the fact is said");
    }

    let worker = format!("audit-delivery:history-{run}");
    let now = Utc::now();
    let until = now + chrono::Duration::seconds(30);
    outbox
        .claim(&delivered.event_id, &worker, until, now)
        .await
        .expect("the claim answers")
        .expect("the claim is taken");
    outbox
        .mark_delivered(&delivered.event_id, &worker, now)
        .await
        .expect("the mark is written");
    outbox
        .claim(&claimed.event_id, &worker, until, now)
        .await
        .expect("the claim answers")
        .expect("the claim is taken");

    // The whole history of the first account, newest first, in two pages.
    let first = outbox
        .history(&account_one, None, 2)
        .await
        .expect("the history answers");
    assert!(
        first.has_more,
        "three stated facts do not fit one page of two"
    );
    let first_ids: Vec<&str> = first
        .entries
        .iter()
        .map(|entry| entry.event.event_id.as_str())
        .collect();
    assert_eq!(
        first_ids,
        vec![pending.event_id.as_str(), claimed.event_id.as_str()],
        "newest first against the real graph"
    );
    assert_eq!(first.entries[0].state, EntryState::Pending);
    assert_eq!(
        first.entries[1].state,
        EntryState::Claimed,
        "claimed is read as claimed over the graph, never as delivered"
    );

    let last = first.entries.last().expect("the page has a last entry");
    let second = outbox
        .history(
            &account_one,
            Some(HistoryCursor {
                occurred_at: last.event.timestamp,
                event_id: last.event.event_id.clone(),
            }),
            2,
        )
        .await
        .expect("the continuation answers");
    assert!(!second.has_more);
    assert_eq!(second.entries.len(), 1);
    assert_eq!(second.entries[0].event.event_id, delivered.event_id);
    assert_eq!(second.entries[0].state, EntryState::Delivered);

    // The other account's history names only its own fact, and the first
    // account's pages never named it.
    let foreign_page = outbox
        .history(&account_two, None, 10)
        .await
        .expect("the history answers");
    assert_eq!(foreign_page.entries.len(), 1);
    assert_eq!(foreign_page.entries[0].event.event_id, foreign.event_id);

    // The queue behind the sources read: the pending fact and the live
    // claim are not both waiting — the claim's lease has not died.
    let queue = outbox.queue(Utc::now()).await.expect("the queue answers");
    assert_eq!(
        queue.waiting, 2,
        "the two pending facts wait; the claimed one does not"
    );

    // The lab is returned at rest, like the 472 walk: podman mode stops
    // what it started before the ownership contract reclaims it, and
    // endpoint mode drops its namespace with the lab.
    lab.rest();
    eprintln!("the lab is at rest: hsp4575 walk finished for run {run}");
}

fn the_timed_event(run: &str, account: &str, name: &str, at: DateTime<Utc>) -> AuditEvent {
    AuditEvent::new(
        format!("{run}-{name}"),
        AuditContext::new(
            format!("hrn:hodei:iam:{account}:User/one"),
            account.to_string(),
            format!("{run}-corr"),
        ),
        at,
        "publish",
        format!("{account}/raw/app/one.bin"),
        Some("sha256:00".to_string()),
        AuditResult::Allowed,
    )
}

/// A tie group larger than the page: seven events at ONE instant
/// (carrying sub-millisecond precision), one newer and one older.
/// The graph window orders by the instant alone, so a window that
/// cuts inside the group returns an arbitrary subset of it; the walk
/// must still visit every event exactly once, in the total order
/// (instant desc, identifier desc) the cursor names.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_durable_history_walks_a_tie_group_without_skipping_or_repeating() {
    let Some(lab) = WalkLab::open("hsp4575tie", "the durable tie walk").await else {
        return;
    };
    let run = nonce();
    let account = format!("hsp4575-tie-{run}");
    let client = lab.client.clone();

    let _catalog = lab.catalog_store().await;
    let outbox = hodei_catalog_storage::DgraphAuditOutbox::new(client.clone());

    let tie = DateTime::from_timestamp(1_700_000_000, 123_456_789).expect("the tie instant");
    let newer = the_timed_event(
        &run,
        &account,
        "tie-newer",
        tie + chrono::Duration::seconds(1),
    );
    let older = the_timed_event(
        &run,
        &account,
        "tie-older",
        tie - chrono::Duration::seconds(1),
    );
    // Scrambled insertion: whichever order the graph keeps inside the
    // tie, a window subset of the group is not the head of the group
    // in identifier order, so a walk that trusted the window alone
    // would lose rows under either direction.
    let mut tied: Vec<AuditEvent> = Vec::new();
    for number in ["04", "01", "07", "02", "05", "03", "06"] {
        tied.push(the_timed_event(
            &run,
            &account,
            &format!("tie-{number}"),
            tie,
        ));
    }
    outbox.put_pending(&newer).await.expect("the fact is said");
    for event in &tied {
        outbox.put_pending(event).await.expect("the fact is said");
    }
    outbox.put_pending(&older).await.expect("the fact is said");

    let mut expected: Vec<String> = vec![newer.event_id.clone()];
    for number in ["07", "06", "05", "04", "03", "02", "01"] {
        expected.push(format!("{run}-tie-{number}"));
    }
    expected.push(older.event_id.clone());

    let mut walked: Vec<String> = Vec::new();
    let mut after: Option<HistoryCursor> = None;
    for _ in 0..10 {
        let page = outbox
            .history(&account, after.take(), 3)
            .await
            .expect("the history answers");
        assert!(page.entries.len() <= 3, "the page holds at most the limit");
        for entry in &page.entries {
            walked.push(entry.event.event_id.clone());
        }
        if !page.has_more {
            break;
        }
        let last = page.entries.last().expect("a page that continues is full");
        after = Some(HistoryCursor {
            occurred_at: last.event.timestamp,
            event_id: last.event.event_id.clone(),
        });
    }
    assert!(after.is_none(), "the walk terminates");
    assert_eq!(
        walked, expected,
        "the whole tie group is walked in total order, nothing skipped, nothing repeated"
    );

    // The tie instant survived the store at full precision: the rows
    // read back carry the same sub-millisecond instant that was stated.
    let whole = outbox
        .history(&account, None, 10)
        .await
        .expect("the history answers");
    assert_eq!(whole.entries.len(), 9);
    assert!(
        whole
            .entries
            .iter()
            .filter(|entry| entry.event.event_id.contains("-tie-0"))
            .all(|entry| entry.event.timestamp == tie),
        "the stated instant is read back unresolved"
    );

    lab.rest();
    eprintln!("the lab is at rest: hsp4575 tie walk finished for run {run}");
}
