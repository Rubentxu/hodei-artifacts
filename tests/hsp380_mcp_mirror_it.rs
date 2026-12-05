//! HSP-380: the mirror of the upstream MCP registry, on the **real** path.
//!
//! The suite `hsp380_mcp_mirror` measures the mirror in process, over a
//! catalog in memory: it is the suite that says what the mirror **does**.
//! This one measures the other half: that what it does survives the **real
//! store** — the real binary started against a real Dgraph, with the real
//! durable writer and its rule that a published version does not change.
//!
//! That rule is exactly where this target earns its name. The catalog keeps
//! one row of version per coordinates, and coordinates that are already
//! there with other content are a conflict **before** the `overwrite` of the
//! publication is even read. The document of the manufacturer is immutable
//! and lives under the coordinates of the descriptor; the record and the
//! state are mutable, and they live under companion coordinates addressed by
//! their content. Under the graph, a second run that wrote mutable content
//! under immutable coordinates would answer `409` on the very second sync.
//! This suite asks for the second sync and refuses a `409`.
//!
//! The upstream is still **a fixture in process** (the live official
//! registry is measured apart, in
//! `docs/community/mcp-registry-upstream.md`): what is real here is the
//! binary, the graph, the durable writer and the catalog's rule.
//!
//! What it needs: a Dgraph alpha (`HODEI_GRAPH_IT_ENDPOINT`). Without it the
//! suite skips itself, and the gate of the pipeline declares `NOT_RUN`.

mod support;

use std::path::{Path, PathBuf};

use serde_json::Value;
use support::mcp_mirror_lab::{UpstreamRecord, the_scripted_upstream, the_upstream};
use support::{Curl, Deployment, FIRST_ACCOUNT};

/// The repository of the mirror, as the raw surface names it.
const MIRROR_REPOSITORY: &str = "mcp-mirror";

/// The upstream of the laboratory: three records, one of them retired.
///
/// The two versions of `weather` are the trap of the upstream, reproduced:
/// the listing orders them **as text** (`1.99.0` before `2.0.0`) and the
/// mark of the latest is on `2.0.0`. The retired one is there so that the
/// hiding of a retirement is measured on the real path too.
fn the_records() -> Vec<UpstreamRecord> {
    vec![
        UpstreamRecord::of("acme/weather", "1.99.0", false),
        UpstreamRecord::of("acme/weather", "2.0.0", true),
        UpstreamRecord::of("acme/retired", "0.1.0", false).with_status("deleted"),
    ]
}

/// The policy of the deployment: alice administers, and the synchronization
/// needs to create the repository of the mirror of the account. One
/// `permit` per action entity type: Cedar does not mix them in one list.
fn the_policy() -> String {
    format!(
        r#"permit(principal == Iam::User::"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice", action == Admin::Action::"AccessAdminApi", resource);
permit(principal == Iam::User::"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice", action in [Artifacts::Action::"CreateRepository", Artifacts::Action::"DownloadAsset"], resource);"#
    )
}

/// A deployment of the laboratory: the real binary on the graph profile,
/// with the mirror declared towards the fixture upstream. Returns the
/// deployment and the **service**: the service stays alive while its handle
/// is held, and dies when it is dropped.
fn the_deployment(upstream_port: u16, page_limit: Option<&str>) -> (Deployment, support::Service) {
    let deployment = Deployment::new();
    deployment.write_policy(&the_policy());
    std::fs::write(
        deployment.directory.path().join("schema.json"),
        std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("config/examples/schema.json"))
            .expect("the schema of the example"),
    )
    .expect("the schema is written");

    let port = support::free_port();
    let public_url = format!("http://127.0.0.1:{port}");
    let upstream_url = format!("http://127.0.0.1:{upstream_port}/");
    let allowed_hosts = format!("127.0.0.1:{upstream_port};private;http");
    let mut environment: Vec<(&str, &str)> = vec![
        ("HODEI_SECURITY__ADMIN_API_ENABLED", "true"),
        ("HODEI_PUBLIC_URL__PUBLIC_BASE_URL", &public_url),
        // The egress allow-list names the fixture upstream and only it: the
        // allow-list of the deployment judges the mirror exactly like it
        // judges a proxy repository.
        ("HODEI_PROXY__ALLOWED_HOSTS", &allowed_hosts),
        ("HODEI_MCP__MIRROR__UPSTREAM__ID", "official"),
        ("HODEI_MCP__MIRROR__UPSTREAM__URL", &upstream_url),
        ("HODEI_MCP__MIRROR__UPSTREAM__SCOPES", "v0.1/"),
    ];
    if let Some(limit) = page_limit {
        environment.push(("HODEI_MCP__MIRROR__PAGE_LIMIT", limit));
    }
    let service = deployment.start_on(port, &environment);
    (deployment, service)
}

/// A body file for a request that carries JSON.
fn the_body_of(deployment: &Deployment, content: &str) -> PathBuf {
    let path = deployment.directory.path().join("body.json");
    std::fs::write(&path, content).expect("the body is written");
    path
}

/// Runs a request that carries a JSON body and answers with the status and
/// the document the service served. The body always lands in a file: an
/// answer without its bytes cannot be asserted, only believed.
fn the_call(
    port: u16,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&Path>,
    into: Option<&Path>,
) -> (u16, Value) {
    let scratch = into.map(Path::to_path_buf).unwrap_or_else(|| {
        std::env::temp_dir().join(format!("hsp380-it-{}-{}", std::process::id(), port))
    });
    let answer = Curl::call(
        port,
        method,
        path,
        token,
        body,
        Some("application/json"),
        Some(&scratch),
    )
    .run();
    assert_ne!(
        answer.status, 0,
        "the service did not answer {method} {path}"
    );
    let document: Value = if answer.body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&answer.body)
            .unwrap_or_else(|error| panic!("the answer of {method} {path} is not JSON: {error}"))
    };
    (answer.status, document)
}

/// The report of a synchronization: the answer carries it nested, with the
/// worklist of the reviewer beside it.
fn the_report(document: &Value) -> &Value {
    document
        .get("report")
        .expect("the answer carries the report of the run")
}

/// The mirror synchronizes the real graph, the second run writes nothing,
/// and only the approved is served.
#[test]
fn the_mirror_synchronizes_the_graph_and_serves_only_the_approved() {
    // The alpha: without it there is nothing to measure, and the suite says
    // so instead of pretending.
    support::graph_profile::skip_unless_configured();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("the runtime of the fixture");
    let upstream = runtime.block_on(the_upstream(the_records()));
    let (deployment, service) = the_deployment(upstream.port, None);
    let port = service.port;
    let alice = support::token(FIRST_ACCOUNT, "alice");

    // The **first** synchronization: the descriptors of the upstream enter
    // the catalog of the graph.
    let body = the_body_of(&deployment, "{}");
    let (status, report) = the_call(
        port,
        "POST",
        "/api/v1/mcp/mirror/sync",
        &alice,
        Some(&body),
        None,
    );
    assert_eq!(
        status,
        200,
        "the first synchronization answers what it did: {}",
        deployment.the_log()
    );
    assert_eq!(
        the_report(&report)["created"],
        3,
        "the three records of the upstream entered"
    );
    assert_eq!(
        the_report(&report)["completed"],
        true,
        "one page is enough for three records"
    );
    assert_eq!(
        the_report(&report)["conflicts"],
        0,
        "nothing collides on the first write"
    );

    // The reading through the **raw surface** is reserved: the records and
    // the documents are there now, and the door stays shut. Alice has the
    // download permission, so the `403` is the reservation and not Cedar.
    for path in [
        format!("/repository/{MIRROR_REPOSITORY}/records/acme/weather/1.99.0.json"),
        format!("/repository/{MIRROR_REPOSITORY}/descriptors/acme/weather/2.0.0.json"),
    ] {
        let answer = Curl::call(port, "GET", &path, &alice, None, None, None).run();
        assert_eq!(
            answer.status, 403,
            "{path}: the pending is not served through the side door"
        );
    }

    // The **second** synchronization over the same graph: the documents are
    // the same bytes, the records say the same substance and are fresh, and
    // nothing is written the second time. The row of version of every
    // content stands — this is the request that answered `409` when the
    // mirror wrote mutable content under immutable coordinates.
    let body = the_body_of(&deployment, "{}");
    let (status, report) = the_call(
        port,
        "POST",
        "/api/v1/mcp/mirror/sync",
        &alice,
        Some(&body),
        None,
    );
    assert_eq!(
        status,
        200,
        "the second synchronization answers what it did: {}",
        deployment.the_log()
    );
    assert_eq!(
        the_report(&report)["created"],
        0,
        "nothing was written the second time"
    );
    assert_eq!(
        the_report(&report)["unchanged"],
        3,
        "the three records were already there"
    );
    assert_eq!(
        the_report(&report)["conflicts"],
        0,
        "no conflict, and no refusal either"
    );

    // The **revision**: the synchronization approves nothing, and the
    // listing shows only what a person approved.
    let body = the_body_of(&deployment, r#"{"decision":"approve"}"#);
    let (status, document) = the_call(
        port,
        "PUT",
        "/api/v1/mcp/mirror/descriptors/acme%2Fweather/versions/2.0.0",
        &alice,
        Some(&body),
        None,
    );
    assert_eq!(status, 200, "the approval is an act of the reviewer");
    assert_eq!(
        document["record"]["approval"]["state"], "approved",
        "the record says that the approval stands"
    );

    // The **listing** of the mirror: the approved one is there with its
    // provenance; the pending version and the retired server are not.
    let into = deployment.directory.path().join("listing.json");
    let (status, listing) = the_call(
        port,
        "GET",
        "/api/v1/mcp/mirror/servers",
        &alice,
        None,
        Some(&into),
    );
    assert_eq!(status, 200, "the listing answers");
    let servers = listing["servers"].as_array().expect("the listing").clone();
    assert_eq!(servers.len(), 1, "only the approved version is served");
    assert_eq!(servers[0]["name"], "acme/weather");
    assert_eq!(servers[0]["version"], "2.0.0");
    assert_eq!(
        servers[0]["provenance"]["is_latest"], true,
        "the mark of the upstream is kept on the real path too"
    );
}

/// A run that stops at its page limit continues where it stopped, over the
/// real graph, and neither run collides with the state of the other.
#[test]
fn the_mirror_resumes_a_run_that_stops_at_its_page_limit() {
    support::graph_profile::skip_unless_configured();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("the runtime of the fixture");
    // One record per page: the upstream paginates, and the run of the
    // mirror has to stop when its limit says so.
    let upstream = runtime.block_on(the_upstream(the_records()));
    let (deployment, service) = the_deployment(upstream.port, Some("1"));
    let port = service.port;
    let alice = support::token(FIRST_ACCOUNT, "alice");

    // The first run reads **one page** and stops: the cursor stays where
    // the page ended, and the watermark does not move.
    let body = the_body_of(&deployment, r#"{"max_pages":1}"#);
    let (status, report) = the_call(
        port,
        "POST",
        "/api/v1/mcp/mirror/sync",
        &alice,
        Some(&body),
        None,
    );
    assert_eq!(
        status,
        200,
        "the cut run answers what it did: {}",
        deployment.the_log()
    );
    assert_eq!(the_report(&report)["pages"], 1, "the run read one page");
    assert_eq!(
        the_report(&report)["completed"],
        false,
        "the run stopped at its limit"
    );
    assert_eq!(the_report(&report)["created"], 1, "one record entered");
    let cursor = the_report(&report)["next_cursor"]
        .as_str()
        .expect("the cursor of the page");
    assert!(!cursor.is_empty(), "the cursor is the upstream's own, kept");

    // The next run continues from that cursor and reaches the end: the two
    // remaining records enter, and the state — written twice now, with two
    // different contents — never collides with the row of the run before
    // it. This is the second half of the rule the graph enforces.
    let body = the_body_of(&deployment, "{}");
    let (status, report) = the_call(
        port,
        "POST",
        "/api/v1/mcp/mirror/sync",
        &alice,
        Some(&body),
        None,
    );
    assert_eq!(
        status,
        200,
        "the continuation answers what it did: {}",
        deployment.the_log()
    );
    assert_eq!(
        the_report(&report)["pages"],
        2,
        "the rest of the listing is two pages"
    );
    assert_eq!(
        the_report(&report)["completed"],
        true,
        "the continuation reaches the end"
    );
    assert_eq!(
        the_report(&report)["created"],
        2,
        "the two records that were left entered"
    );
    assert_eq!(
        the_report(&report)["resumed_from"],
        cursor,
        "the run resumed where the other stopped"
    );
}

/// Two runs that overlap over the **state** of the synchronization, on the
/// real graph: the first one stands at the upstream — the fixture holds
/// its page — having already read the state, and a whole second run
/// commits in between with a listing that moved. The commit of the first
/// one is then **stale**: with an unconditional write it would move the
/// watermark backwards, and the run that follows would ask the upstream
/// for less than what the run in between already saw.
///
/// The barrier is the fixture itself: the held request is a request that
/// arrived and waits, so the run it belongs to is parked at a point where
/// its state has been read and its commit has not happened. There is no
/// sleep and there is no probability: either the interleaving is exactly
/// this one, or the test does not end.
#[test]
fn two_runs_that_overlap_leave_the_watermark_of_the_newest_one() {
    support::graph_profile::skip_unless_configured();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("the runtime of the fixture");
    // The script: the first request is held, and the listing it will see
    // is **older** than the one the run in between sees.
    let older = vec![
        UpstreamRecord::of("acme/older", "1.0.0", false).with_updated_at("2026-11-01T00:00:00Z"),
    ];
    let newer = vec![
        UpstreamRecord::of("acme/newer", "1.0.0", false).with_updated_at("2026-11-02T00:00:00Z"),
    ];
    let upstream = runtime.block_on(the_scripted_upstream(vec![older, newer], Some(1)));
    let (deployment, service) = the_deployment(upstream.port, None);
    let port = service.port;
    let alice = support::token(FIRST_ACCOUNT, "alice");
    let body = the_body_of(&deployment, "{}");

    // The stale run: its request goes out and stops at the upstream.
    let held = {
        let alice = alice.clone();
        let body = body.clone();
        std::thread::spawn(move || {
            the_call(
                port,
                "POST",
                "/api/v1/mcp/mirror/sync",
                &alice,
                Some(&body),
                None,
            )
        })
    };
    runtime.block_on(upstream.hold_arrived.notified());

    // The whole run in between: a listing that moved, committed whole
    // over the real graph.
    let (status, full) = the_call(
        port,
        "POST",
        "/api/v1/mcp/mirror/sync",
        &alice,
        Some(&body),
        None,
    );
    assert_eq!(
        status,
        200,
        "the run in between answers what it did: {}",
        deployment.the_log()
    );
    assert_eq!(
        the_report(&full)["completed"],
        true,
        "the run in between reaches the end"
    );
    assert!(
        !the_report(&full)["watermark"].is_null(),
        "the run in between leaves its watermark behind"
    );

    // The door opens: the stale run continues, reads its **older**
    // listing, and commits.
    upstream.hold_release.notify_one();
    let (status, stale) = held.join().expect("the held run ends");
    assert_eq!(
        status,
        200,
        "the stale run answers what it did: {}",
        deployment.the_log()
    );
    assert_eq!(
        the_report(&stale)["completed"],
        true,
        "the stale run reaches the end of the listing it saw"
    );

    // The run that follows says what it asked the upstream with: the
    // watermark the run in between left, not the one the stale writer saw.
    let (status, third) = the_call(
        port,
        "POST",
        "/api/v1/mcp/mirror/sync",
        &alice,
        Some(&body),
        None,
    );
    assert_eq!(
        status,
        200,
        "the run that follows answers what it did: {}",
        deployment.the_log()
    );
    assert_eq!(
        the_report(&third)["updated_since"],
        the_report(&full)["watermark"],
        "the watermark never moves backwards, not even under a stale writer over the graph"
    );
    assert_eq!(
        the_report(&third)["resumed_from"],
        Value::Null,
        "the cursor of the run that completed stands"
    );
}
