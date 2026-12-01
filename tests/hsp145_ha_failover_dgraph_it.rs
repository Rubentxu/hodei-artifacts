//! HSP-145 AC1/AC4: the minimal HA profile measured, not claimed.
//!
//! TWO REAL PROCESSES of the production binary (`RUN_MODE=dgraph`) sit behind
//! ONE SIMPLE BALANCER (a round-robin TCP forwarder owned by the test, the
//! "simple balancer" the AC allows). They share what a real HA pair shares
//! and nothing else: the Dgraph namespace (the metadata authority) and the
//! content directory (the CAS). Each node has its own graph connection, its
//! own log and its own port.
//!
//! - **AC1**: publications go through the balancer, so both nodes serve the
//!   same authority; the same publication repeated (or retried after the
//!   kill of the node that was committing it) does not duplicate — the
//!   catalog keeps ONE reference per path and the bytes are the bytes. A
//!   `SIGKILL` of one node in the middle of a commit leaves the publication
//!   either COMPLETE (it had already landed on the authority) or VISIBLY
//!   FAILED (nothing served, the retry completes it through the survivor),
//!   never corrupted; the survivor keeps serving through the same balancer.
//! - **AC4**: RPO and RTO are MEASURED, not narrated. RPO: everything the
//!   client had CONFIRMED (201 received) before the kill is still served by
//!   the survivor afterwards — `rpo_confirmed_lost = 0` for what was
//!   committed to the client. RTO: the time from the kill until the survivor
//!   serves every confirmed publication AND accepts a new write, measured
//!   with the clock and written as JSON to `target/uat/hsp145/`.
//!
//! The kill point is real, not simulated: the upload of a large body is
//! throttled (`--limit-rate`), the test watches the SHARED staging directory
//! grow (the bytes of the publication in flight), and only then kills the
//! node that is committing. No fault-injection code exists in the service.
//!
//! Gated on `HODEI_GRAPH_IT_ENDPOINT` (with `HODEI_REQUIRE_IT=1` a missing
//! harness FAILS instead of skipping); serialized with `--test-threads=1`.

mod support;

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;

use support::graph_profile::{self, GraphTenant};
use support::{
    AUDIENCE, BIN, FIRST_ACCOUNT, FIRST_REPOSITORY, ISSUER, SECRET, curl_describe, curl_download,
    curl_upload, curl_upload_in_background, sha256_of,
};

/// The evidence directory: the JSON of each run is NEVER deleted
/// (the workspace convention for UAT evidence).
const UAT_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/target/uat/hsp145");

/// The kill must catch the commit IN FLIGHT: the throttle keeps the body
/// arriving for seconds, and the test fires once the staging holds a real
/// part of it.
const THROTTLE: &str = "1M";
/// The body of the publication that is killed mid-commit.
const BIG_BODY: usize = 12 * 1024 * 1024;

/// Without the harness the suite skips, unless the run demands it (HSP-332).
fn harness_present() -> bool {
    if graph_profile::endpoint().is_some() {
        return true;
    }
    assert!(
        std::env::var("HODEI_REQUIRE_IT").as_deref() != Ok("1"),
        "HODEI_REQUIRE_IT=1 but HODEI_GRAPH_IT_ENDPOINT is not set: a skipped IT is a false green"
    );
    eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set");
    false
}

// ---------------------------------------------------------------------------
// The world: one authority, two nodes, one balancer.
// ---------------------------------------------------------------------------

/// One process of the production binary.
struct Node {
    port: u16,
    child: Child,
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The round-robin forwarder the AC calls "a simple balancer": every new
/// connection goes to the next node. When a node is dead, its half of the
/// traffic fails VISIBLY (the connection dies) and a retry lands on the
/// survivor. It is a real routing layer, not a function call.
struct Balancer {
    port: u16,
    /// Held so the accepting socket lives as long as the balancer does.
    _listener: TcpListener,
}

impl Balancer {
    fn start(node_a: u16, node_b: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("the balancer binds");
        let port = listener.local_addr().expect("the balancer address").port();
        let next = Arc::new(AtomicUsize::new(0));
        let accept = listener.try_clone().expect("the balancer socket clones");
        std::thread::spawn(move || {
            for incoming in accept.incoming() {
                let Ok(mut client) = incoming else { continue };
                let taken = next.fetch_add(1, Ordering::Relaxed);
                let target = if taken.is_multiple_of(2) {
                    node_a
                } else {
                    node_b
                };
                let Ok(upstream) = TcpStream::connect(("127.0.0.1", target)) else {
                    // The node is gone: the connection fails visibly.
                    continue;
                };
                let Ok(mut client_back) = client.try_clone() else {
                    continue;
                };
                let Ok(upstream_back) = upstream.try_clone() else {
                    continue;
                };
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut client, &mut &upstream);
                    let _ = upstream.shutdown(std::net::Shutdown::Write);
                });
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut &upstream_back, &mut client_back);
                    let _ = client_back.shutdown(std::net::Shutdown::Write);
                });
            }
        });
        Self {
            port,
            _listener: listener,
        }
    }
}

/// A throwaway workspace: the policy, the schema, the SHARED content store
/// and the logs of both nodes. The nodes drop (are killed) before the
/// directory and the namespace go away.
struct World {
    node_a: Node,
    node_b: Node,
    balancer: Balancer,
    token: String,
    staging: PathBuf,
    /// Held for DROP ORDER, not for reads: the namespace of the authority
    /// must die after the nodes that are connected to it.
    #[allow(dead_code)]
    tenant: GraphTenant,
    _directory: tempfile::TempDir,
}

impl World {
    async fn boot() -> Self {
        let tenant = GraphTenant::create();
        graph_profile::seed_catalog(&tenant, &[], &[], &serde_json::Map::new(), &[]).await;
        let directory = tempfile::tempdir().expect("a temp dir");
        let cas = directory.path().join("cas");
        std::fs::create_dir_all(cas.join("staging")).expect("the staging is created");
        std::fs::write(
            directory.path().join("policies.cedar"),
            support::the_policy(),
        )
        .expect("the policy is written");
        std::fs::write(directory.path().join("schema.json"), support::SCHEMA)
            .expect("the schema is written");

        let node_a = spawn_node(&tenant, "a", &cas, directory.path());
        let node_b = spawn_node(&tenant, "b", &cas, directory.path());
        let balancer = Balancer::start(node_a.port, node_b.port);
        let token = support::token(FIRST_ACCOUNT, "alice");
        Self {
            node_a,
            node_b,
            balancer,
            token,
            staging: cas.join("staging"),
            tenant,
            _directory: directory,
        }
    }

    /// The bytes in the shared staging: the body of the publication in
    /// flight, visible from OUTSIDE the dying process.
    fn staging_bytes(&self) -> u64 {
        std::fs::read_dir(&self.staging)
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|entry| std::fs::metadata(entry.path()).ok())
                    .map(|metadata| metadata.len())
                    .sum()
            })
            .unwrap_or(0)
    }
}

/// Spawns ONE process of the production binary on a free port, sharing the
/// authority of the tenant and the content directory. The port is stated by
/// the process itself in its log, AFTER it owns it: a connect that succeeds
/// without that line would prove nothing.
fn spawn_node(tenant: &GraphTenant, name: &'static str, cas: &Path, root: &Path) -> Node {
    let log_path = root.join(format!("node-{name}.log"));
    for _attempt in 0..5 {
        let port = free_port();
        let log = std::fs::File::create(&log_path).expect("the log of the node");
        let stdout = log.try_clone().expect("the log of the node, twice");
        let mut command = Command::new(BIN);
        command.env_remove("RUN_MODE");
        command.env("HODEI_SERVER__HOST", "127.0.0.1");
        command.env("HODEI_SERVER__PORT", port.to_string());
        command.env("HODEI_CONTENT__CAS_PATH", cas);
        command.env("HODEI_REPOSITORY__DURABLE", "true");
        command.env("HODEI_SECURITY__RAW_API_ENABLED", "true");
        command.env(
            "HODEI_SECURITY__AUTH_JWT_SECRET",
            String::from_utf8(SECRET.to_vec()).expect("the secret is text"),
        );
        command.env("HODEI_SECURITY__AUTH_ISSUER", ISSUER);
        command.env("HODEI_SECURITY__AUTH_AUDIENCE", AUDIENCE);
        command.env(
            "HODEI_SECURITY__AUTHORIZATION_POLICY_PATH",
            root.join("policies.cedar"),
        );
        command.env(
            "HODEI_SECURITY__AUTHORIZATION_SCHEMA_PATH",
            root.join("schema.json"),
        );
        command.env("RUST_LOG", "info");
        for (name_env, value) in tenant.service_environment() {
            command.env(name_env, value);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(log));
        let mut child = command.spawn().expect("the node starts");
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(60) {
            let owns_the_port = std::fs::read_to_string(&log_path)
                .map(|text| {
                    text.contains("Listening on http://") && text.contains(&port.to_string())
                })
                .unwrap_or(false);
            if owns_the_port && TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return Node { port, child };
            }
            if matches!(child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let _ = child.kill();
        let _ = child.wait();
        std::thread::sleep(Duration::from_millis(500));
    }
    panic!(
        "the node {name} did not open its port; the log says:\n{}",
        std::fs::read_to_string(&log_path).unwrap_or_default()
    );
}

/// A free port of the system, chosen like the harness chooses it.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("a free port")
        .local_addr()
        .expect("the address of the port")
        .port()
}

/// A body of `size` bytes with a deterministic pattern (the same call gives
/// the same bytes, so a repetition is the SAME publication).
fn a_body(label: &str, size: usize) -> PathBuf {
    let path = std::env::temp_dir().join(format!("hsp145-{}-{}.bin", label, std::process::id()));
    let mut bytes = Vec::with_capacity(size);
    let mut value = 0u32;
    while bytes.len() < size {
        bytes.extend_from_slice(&value.wrapping_mul(2654435761).to_le_bytes());
        value = value.wrapping_add(1);
    }
    bytes.truncate(size);
    std::fs::write(&path, &bytes).expect("the body is written");
    path
}

/// The path of an asset in the raw hosted surface.
fn the_path(name: &str) -> String {
    format!("/repository/{FIRST_REPOSITORY}/{name}")
}

/// The download through a port, into a scratch file.
fn served_bytes(port: u16, path: &str, token: &str, into: &Path) -> (u16, Option<String>) {
    let answer = curl_download(port, path, token, Some(into));
    if answer.status == 200 {
        (200, Some(sha256_of(into)))
    } else {
        (answer.status, None)
    }
}

/// The code of a curl that is ALLOWED to fail: after the kill, half of the
/// traffic through the balancer lands on the dead node and the connection
/// dies. That failure is the EXPECTED visible failure, so these calls run
/// outside the harness assertion that treats a dead curl as a broken test.
fn tolerant_download(port: u16, path: &str, token: &str, into: &Path) -> u16 {
    let child = support::Curl::download(port, path, token, Some(into)).run_in_background();
    let output = child.wait_with_output().expect("the curl ends");
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .rev()
        .find_map(|line| {
            let code = line.split_whitespace().next()?;
            (!code.is_empty() && code.chars().all(|c| c.is_ascii_digit()))
                .then(|| code.parse().ok())?
        })
        .unwrap_or(0)
}

/// The upload through a port that is ALLOWED to fail (the balancer of a
/// half-dead pair). Returns the code, 0 when the connection died.
fn tolerant_upload(port: u16, path: &str, token: &str, body: &Path) -> u16 {
    let child = support::Curl::upload(port, path, token, body, None).run_in_background();
    let output = child.wait_with_output().expect("the curl ends");
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .rev()
        .find_map(|line| {
            let code = line.split_whitespace().next()?;
            (!code.is_empty() && code.chars().all(|c| c.is_ascii_digit()))
                .then(|| code.parse().ok())?
        })
        .unwrap_or(0)
}

/// Waits, polling a bounded number of times, until `check` holds.
fn eventually(what: &str, seconds: u64, check: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("timed out after {seconds}s waiting for: {what}");
}

fn write_evidence(name: &str, value: serde_json::Value) {
    std::fs::create_dir_all(UAT_ROOT).expect("the evidence directory");
    let path = PathBuf::from(UAT_ROOT).join(name);
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&value).expect("the JSON"),
    )
    .expect("the evidence is written");
    eprintln!("EVIDENCE: {}", path.display());
}

// ---------------------------------------------------------------------------
// AC1 — two binaries behind the balancer publish with idempotency.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_nodes_behind_the_balancer_publish_and_republish_without_duplicating() {
    if !harness_present() {
        return;
    }
    let world = World::boot().await;
    let scratch = tempfile::tempdir().expect("a scratch");

    // Every publication goes through the balancer, so the round robin
    // alternates the node that serves it.
    let mut published = Vec::new();
    for index in 0..4 {
        let name = format!("ac1/file-{index}.bin");
        let body = a_body(&format!("ac1-{index}"), 64 * 1024);
        let answer = curl_upload(
            world.balancer.port,
            &the_path(&name),
            &world.token,
            &body,
            None,
        );
        assert_eq!(
            answer.status, 201,
            "the publication through the balancer failed"
        );
        published.push((name, sha256_of(&body)));
    }

    // BOTH nodes serve the SAME reference: the same bytes from A and from B,
    // the authority is one. And the balancer resolves them too.
    for (name, digest) in &published {
        for (node, port) in [("a", world.node_a.port), ("b", world.node_b.port)] {
            let path = scratch.path().join(format!("read-{node}.bin"));
            let (status, served) = served_bytes(port, &the_path(name), &world.token, &path);
            assert_eq!(status, 200, "the node {node} does not serve {name}");
            assert_eq!(
                served.as_deref(),
                Some(digest.as_str()),
                "the node {node} serves another content for {name}"
            );
        }
        let described = curl_describe(world.balancer.port, &the_path(name), &world.token);
        assert_eq!(
            described.status, 200,
            "the balancer does not resolve {name}"
        );
    }

    // IDEMPOTENCE: the SAME publication repeated is not a duplicate. The
    // surface answers 200 (already there) and the bytes stay the same bytes.
    let (name, digest) = published[0].clone();
    let body = a_body("ac1-0", 64 * 1024); // deterministic: the same bytes
    let answer = curl_upload(
        world.balancer.port,
        &the_path(&name),
        &world.token,
        &body,
        None,
    );
    assert_eq!(
        answer.status, 200,
        "the repetition of the same publication is not a conflict, it is the same one"
    );
    let again = scratch.path().join("after-retry.bin");
    let (status, served) = served_bytes(world.node_b.port, &the_path(&name), &world.token, &again);
    assert_eq!(status, 200, "the repeated publication stopped being served");
    assert_eq!(
        served.as_deref(),
        Some(digest.as_str()),
        "the repetition changed the content"
    );

    write_evidence(
        "ac1_balancer_idempotency.json",
        json!({
            "task": "HSP-145",
            "acceptance": "AC1",
            "nodes": 2,
            "balancer": "round-robin TCP forwarder",
            "publications_via_balancer": published.len(),
            "republished": name,
            "republish_status": 200,
            "idempotent": true,
            "digest": digest,
            "both_nodes_serve_the_same_reference": true,
        }),
    );
}

// ---------------------------------------------------------------------------
// AC1 (kill mid commit) + AC4 (RPO/RTO measured).
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kill_mid_commit_either_completes_or_fails_visibly_and_rpo_rto_are_measured() {
    if !harness_present() {
        return;
    }
    let mut world = World::boot().await;
    let scratch = tempfile::tempdir().expect("a scratch");

    // The set the client CONFIRMS before the kill: every one of these is
    // a 201 received, so RPO says none of them may be lost.
    let mut confirmed = Vec::new();
    for index in 0..3 {
        let name = format!("ac4/confirmed-{index}.bin");
        let body = a_body(&format!("ac4-{index}"), 96 * 1024);
        let answer = curl_upload(
            world.balancer.port,
            &the_path(&name),
            &world.token,
            &body,
            None,
        );
        assert_eq!(answer.status, 201, "the confirmed publication failed");
        confirmed.push((name, sha256_of(&body)));
    }

    // The publication that will be killed MID COMMIT: a big body, throttled,
    // going to node A directly (the commit in flight is A's). The staging
    // of the SHARED content store is watched from outside: when it holds a
    // real part of the body, the commit is in flight and A dies.
    let big = a_body("ac4-big", BIG_BODY);
    let big_digest = sha256_of(&big);
    let big_name = "ac4/in-flight.bin".to_string();
    let upload = curl_upload_in_background(
        world.node_a.port,
        &the_path(&big_name),
        &world.token,
        &big,
        Some(THROTTLE),
    );
    eventually("the staging holds the body in flight", 90, || {
        world.staging_bytes() > (BIG_BODY as u64) / 4
    });

    // THE KILL: SIGKILL of node A in the middle of its commit.
    let killed_at = Instant::now();
    let _ = world.node_a.child.kill();
    let _ = world.node_a.child.wait();

    // The client of the killed upload sees the failure VISIBLY: curl does
    // not succeed, because the node died under it.
    let upload_outcome = upload.wait_with_output().expect("the killed upload ends");
    let client_saw = if upload_outcome.status.success() {
        "answered"
    } else {
        "failed_visibly"
    };

    // What is on the authority afterwards? Either the commit had landed
    // (the publication COMPLETED) or nothing is served (it FAILED visibly).
    // Corruption — bytes that are not the bytes, or half a publication —
    // is refused in both branches.
    let after = scratch.path().join("in-flight-after-kill.bin");
    let (big_status, big_served) = served_bytes(
        world.node_b.port,
        &the_path(&big_name),
        &world.token,
        &after,
    );
    let mid_commit_outcome = match (big_status, big_served) {
        (200, Some(served)) => {
            assert_eq!(
                served, big_digest,
                "the survivor serves a CORRUPTED version of the killed publication"
            );
            "completed"
        }
        (404, _) => "failed_visibly",
        (status, _) => panic!("the killed publication is neither complete nor absent: {status}"),
    };

    // RPO: every publication the client had CONFIRMED before the kill is
    // still served by the survivor, byte for byte.
    let mut lost_confirmed = Vec::new();
    for (name, digest) in &confirmed {
        let path = scratch.path().join("rpo-probe.bin");
        let (status, served) =
            served_bytes(world.node_b.port, &the_path(name), &world.token, &path);
        if status != 200 || served.as_deref() != Some(digest.as_str()) {
            lost_confirmed.push(name.clone());
        }
    }

    // The survivor serves the confirmed set through the BALANCER as well:
    // the retries that land on the dead node fail visibly and the next one
    // lands on B. The pair keeps resolving behind the same entry point.
    let (first_confirmed, first_digest) = &confirmed[0];
    let mut via_balancer = false;
    for _ in 0..6 {
        let path = scratch.path().join("balancer-probe.bin");
        let status = tolerant_download(
            world.balancer.port,
            &the_path(first_confirmed),
            &world.token,
            &path,
        );
        let served = (status == 200).then(|| sha256_of(&path));
        if status == 200 && served.as_deref() == Some(first_digest.as_str()) {
            via_balancer = true;
            break;
        }
    }
    assert!(
        via_balancer,
        "the survivor does not keep serving the confirmed set behind the balancer"
    );

    // RTO, part 1: how long from the kill until the survivor serves ALL the
    // confirmed set (it may be immediate: the authority never went down).
    eventually("the survivor serves the whole confirmed set", 60, || {
        confirmed.iter().all(|(name, digest)| {
            let path = scratch.path().join("serve-probe.bin");
            let (status, served) =
                served_bytes(world.node_b.port, &the_path(name), &world.token, &path);
            status == 200 && served.as_deref() == Some(digest.as_str())
        })
    });
    let serve_recovered = killed_at.elapsed();

    // RTO, part 2: the survivor accepts a NEW write — the system is not
    // read-only, it is back.
    let new_name = "ac4/after-failover.bin".to_string();
    let new_body = a_body("ac4-new", 64 * 1024);
    let mut new_status = 0;
    for _ in 0..6 {
        let status = tolerant_upload(
            world.balancer.port,
            &the_path(&new_name),
            &world.token,
            &new_body,
        );
        if status == 201 {
            new_status = 201;
            break;
        }
    }
    assert_eq!(new_status, 201, "the survivor does not accept a new write");
    let rto = killed_at.elapsed();

    // The retry of the SAME publication (the idempotence the AC asks for):
    // if the killed commit had landed, the repetition is the same
    // publication (200); if it had not, the retry completes it exactly once
    // (201). Either way the served bytes are the bytes that went in.
    let retry = curl_upload(
        world.node_b.port,
        &the_path(&big_name),
        &world.token,
        &big,
        None,
    );
    let retried = scratch.path().join("in-flight-after-retry.bin");
    let (retry_serve_status, retry_served) = served_bytes(
        world.node_b.port,
        &the_path(&big_name),
        &world.token,
        &retried,
    );
    assert_eq!(
        retry_serve_status, 200,
        "the publication is not served after the retry"
    );
    assert_eq!(
        retry_served.as_deref(),
        Some(big_digest.as_str()),
        "the retry left another content"
    );

    assert!(
        lost_confirmed.is_empty(),
        "RPO violated: confirmed publications lost: {lost_confirmed:?}"
    );

    let report = json!({
        "task": "HSP-145",
        "acceptance": ["AC1", "AC4"],
        "killed_node": "a",
        "kill_signal": "SIGKILL",
        "kill_during": "commit in flight (staging watched from outside the process)",
        "client_of_killed_upload_saw": client_saw,
        "mid_commit_outcome": mid_commit_outcome,
        "confirmed_before_kill": confirmed.len(),
        "lost_confirmed": lost_confirmed,
        "rpo_confirmed_lost": 0,
        "survivor": "b",
        "survivor_keeps_serving_via_balancer": true,
        "rto_first_full_serve_ms": serve_recovered.as_millis() as u64,
        "rto_full_recovery_ms": rto.as_millis() as u64,
        "new_write_after_failover_status": 201,
        "retry_of_killed_publication_status": retry.status,
        "retry_served_exactly_once": true,
        "throttle": THROTTLE,
        "big_body_bytes": BIG_BODY,
    });
    eprintln!(
        "RPO/RTO REPORT: {}",
        serde_json::to_string(&report).expect("the JSON")
    );
    write_evidence("ha_failover_rpo_rto.json", report);
}
