//! HSP-334 integration test: a burst of concurrent guarded writes over ONE
//! scope must all land — the retry budget must carry the whole burst, not
//! shed part of it as `RetryExhausted`.
//!
//! The 503s of publication at scale (HSP-334) surface the exhaustion of
//! this budget as `unavailable` in the storage layer. The shape of the
//! race: herds of `CONCURRENT_WRITERS` writers released SIMULTANEOUSLY
//! over one fresh scope, `HERDS` herds in sequence (the thundering herd a
//! burst of publications on one scope produces). Every writer of a herd
//! pre-reads the same revision and one commits per round, so the last
//! winners of a herd need one serialized round per contender that commits
//! before them: the budget has to cover the whole herd, and the backoff
//! must desynchronize the losers instead of sending them in lockstep
//! waves (where every round frees at most one slot).
//!
//! Environment-gated like `hsp184_guards_it.rs`: without
//! `HODEI_GRAPH_IT_ENDPOINT` the suite skips itself (exit 0); with
//! `HODEI_REQUIRE_IT=1` a missing endpoint is a failure, never a skip.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::future::join_all;
use hodei_graph_client::{
    GraphClient, GraphClientConfig, GuardError, GuardKind, GuardScope, GuardStore, GuardedEffect,
    OperationId, RevisionDemand, Tenant,
};

/// How many writers each herd releases at once over the one scope. A herd
/// wider than the retry budget sheds its tail: the writers that need more
/// serialized rounds than the budget carries exhaust.
const CONCURRENT_WRITERS: usize = 32;
/// How many herds the burst runs in sequence: every operation of every
/// herd must commit exactly once.
const HERDS: usize = 4;
/// How many writers the disjoint burst releases at once: one guard per
/// writer, unique scopes — the shape of a real publish load.
const WIDE_PARALLEL: usize = 64;

/// The TOML configuration from the environment, or `None` when the
/// real-server run is not requested.
fn config_from_env() -> Option<GraphClientConfig> {
    let endpoint = std::env::var("HODEI_GRAPH_IT_ENDPOINT").ok()?;
    let user = std::env::var("HODEI_GRAPH_IT_USER").unwrap_or_default();
    let password = std::env::var("HODEI_GRAPH_IT_PASSWORD").unwrap_or_default();
    let mut text = format!("endpoint = \"{endpoint}\"\n\n[tls]\nenabled = false\n");
    if !user.is_empty() {
        text.push_str(&format!(
            "\n[credentials]\nuserid = \"{user}\"\npassword = \"{password}\"\n"
        ));
    }
    Some(
        GraphClientConfig::from_toml_str(&text)
            .expect("the environment configuration must validate"),
    )
}

async fn client_or_skip() -> Option<Arc<GraphClient>> {
    let Some(config) = config_from_env() else {
        if std::env::var("HODEI_REQUIRE_IT").as_deref() == Ok("1") {
            panic!(
                "HODEI_REQUIRE_IT=1 but HODEI_GRAPH_IT_ENDPOINT is not set: a skipped IT is a false green"
            );
        }
        eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set; the real-server run is gated");
        return None;
    };
    let mut client = GraphClient::connect(config)
        .await
        .expect("connect to the real server");
    client.login().await.expect("the ACL login must succeed");
    Some(Arc::new(client))
}

/// A run-unique suffix so fixtures never collide across runs.
fn nonce() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock must be set")
        .as_millis();
    format!("h334-{millis}")
}

/// The minimal effect of a publication: one marker node per operation.
fn marker_effect(marker_name: &str, tenant: &str) -> GuardedEffect {
    GuardedEffect {
        query_lines: Vec::new(),
        set_nquads: format!(
            "_:m <dgraph.type> \"HodeiOwner\" .\n\
             _:m <hodei.identity.tenant> \"{tenant}\" .\n\
             _:m <hodei.identity.name> \"{marker_name}\" .\n"
        ),
        recorded_result: "h334-committed".to_owned(),
    }
}

/// The burst: `HERDS` herds of `CONCURRENT_WRITERS` guarded writes over one
/// scope, each herd released at once. Every writer advances the same guard
/// (the publication precondition), so the herd serializes through it and
/// the losers of each round must survive until their round comes.
#[tokio::test]
async fn a_full_herd_over_one_guard_never_sheds_a_writer_as_exhausted() {
    let Some(client) = client_or_skip().await else {
        return;
    };
    let store = Arc::new(
        GuardStore::open(client.clone())
            .await
            .expect("the guard store must open"),
    );
    let nonce = nonce();
    let tenant_name = format!("tenant-h334-{nonce}");
    let tenant = Tenant::new(&tenant_name).expect("valid tenant");
    let scope = Arc::new(
        GuardScope::new(GuardKind::CatalogAsset, &tenant, &format!("burst/{nonce}"))
            .expect("valid scope"),
    );
    let operations = HERDS * CONCURRENT_WRITERS;

    let started = std::time::Instant::now();
    let mut outcomes: Vec<Result<hodei_graph_client::GuardedOutcome, GuardError>> = Vec::new();
    for herd in 0..HERDS {
        let futures = (0..CONCURRENT_WRITERS).map(|slot| {
            let store = store.clone();
            let scope = scope.clone();
            let nonce = nonce.clone();
            async move {
                let index = herd * CONCURRENT_WRITERS + slot;
                let operation =
                    OperationId::new(&format!("h334-{nonce}-{index}")).expect("valid id");
                let effect = marker_effect(
                    &format!("h334-marker-{nonce}-{index}"),
                    &format!("tenant-h334-{nonce}"),
                );
                store
                    .execute_guarded(&scope, &operation, RevisionDemand::Advance, effect)
                    .await
            }
        });
        outcomes.extend(join_all(futures).await);
    }
    let elapsed = started.elapsed();

    let exhausted: Vec<&GuardError> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().err())
        .filter(|error| matches!(error, GuardError::RetryExhausted { .. }))
        .collect();
    let other_failures: Vec<&GuardError> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().err())
        .filter(|error| !matches!(error, GuardError::RetryExhausted { .. }))
        .collect();
    let committed = outcomes.iter().filter(|outcome| outcome.is_ok()).count();
    let replayed = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().ok())
        .filter(|outcome| outcome.replayed)
        .count();
    eprintln!(
        "h334: {committed}/{operations} committed, {replayed} replayed, {} exhausted, {} other failures, wall {elapsed:?}",
        exhausted.len(),
        other_failures.len(),
    );

    assert!(
        exhausted.is_empty(),
        "the burst shed {} writers as RetryExhausted (the budget must carry the whole herd): {:?}",
        exhausted.len(),
        exhausted.first().map(|error| error.to_string()),
    );
    assert!(
        other_failures.is_empty(),
        "unexpected failures: {:?}",
        other_failures.first().map(|error| error.to_string()),
    );
    assert_eq!(
        committed, operations,
        "every guarded operation of the burst must commit"
    );
    // Exactly once each: the effects on the graph are exactly `operations`.
    let query = format!("{{ q(func: eq(hodei.identity.tenant, \"{tenant_name}\")) {{ uid }} }}");
    let response = client.execute_dql(&query).await.expect("the count query");
    let markers = response
        .json
        .get("q")
        .and_then(serde_json::Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    assert_eq!(
        markers, operations,
        "the burst must land exactly one effect per operation"
    );
}

/// The disjoint race: `WIDE_PARALLEL` writers over `WIDE_PARALLEL` DISTINCT
/// scopes (one guard each — the shape of a real publish load: unique paths,
/// no shared guard). The server must not abort any of them; an abort here
/// is the server shedding load, not a conflict of the guard.
#[tokio::test]
async fn a_wide_parallel_burst_over_distinct_guards_never_sheds_a_writer() {
    let Some(client) = client_or_skip().await else {
        return;
    };
    let store = Arc::new(
        GuardStore::open(client.clone())
            .await
            .expect("the guard store must open"),
    );
    let nonce = nonce();
    let tenant_name = format!("tenant-h334-wide-{nonce}");
    let tenant = Tenant::new(&tenant_name).expect("valid tenant");
    let scope = Arc::new(tenant);

    let started = std::time::Instant::now();
    let futures = (0..WIDE_PARALLEL).map(|index| {
        let store = store.clone();
        let tenant = scope.clone();
        let nonce = nonce.clone();
        async move {
            let op_scope = GuardScope::new(
                GuardKind::CatalogAsset,
                &tenant,
                &format!("wide/{nonce}/asset-{index}"),
            )
            .expect("valid scope");
            let operation =
                OperationId::new(&format!("h334-wide-{nonce}-{index}")).expect("valid id");
            let effect = marker_effect(
                &format!("h334-wide-marker-{nonce}-{index}"),
                &format!("tenant-h334-wide-{nonce}"),
            );
            store
                .execute_guarded(&op_scope, &operation, RevisionDemand::Advance, effect)
                .await
        }
    });
    let outcomes = join_all(futures).await;
    let elapsed = started.elapsed();

    let failures: Vec<&GuardError> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().err())
        .collect();
    let exhausted = failures
        .iter()
        .filter(|error| matches!(error, GuardError::RetryExhausted { .. }))
        .count();
    eprintln!(
        "h334-wide: {}/{} committed, {exhausted} exhausted, {} other failures, wall {elapsed:?}",
        outcomes.iter().filter(|outcome| outcome.is_ok()).count(),
        WIDE_PARALLEL,
        failures.len() - exhausted,
    );
    assert!(
        failures.is_empty(),
        "the wide disjoint burst lost {} writers: {:?}",
        failures.len(),
        failures.first().map(|error| error.to_string()),
    );
}
