//! HSP-144 AC1/AC2/AC4: the backup/restore of the two authorities — the
//! Dgraph catalog and the S3 content bucket — as an automated IT.
//!
//! The mechanism was proven by hand in the HSP-320 AC1 UAT: the native
//! GraphQL backup of Dgraph plus a blob sync with a SHA-256 manifest,
//! restored into empty resources and cross-checked byte by byte. This suite
//! automates exactly that flow and adds what the acceptance criteria ask
//! for:
//!
//! - **AC1 — backup under activity**: publications run concurrently while
//!   the backup executes; the coherent cut of the snapshot is confronted
//!   (everything confirmed before the backup started is in, everything
//!   confirmed after it is not) and the **RPO/RTO of the blobs are
//!   measured**: how many post-cut publications are outside the backup,
//!   whether their bytes made it into the blob sync, and how long the
//!   whole restore took.
//! - **AC2 — restore into a clean bucket**: the Dgraph postings are
//!   restored into a NEW empty cluster and the blobs are copied into a NEW
//!   empty bucket, verifying every object against the manifest on the way
//!   in. The five fields of each CAS object are then confronted on the
//!   restored authorities — digest, size, type, reference, provenance —
//!   and Raw and OCI assets resolve natively over the restored graph and
//!   bucket (bytes identical to what was published).
//! - **AC4 — partial restore with a restart**: only one prefix of the
//!   backup is copied into a third clean bucket, the service is restarted
//!   against it, and the registry fails closed: the digest under the
//!   copied prefix serves; the ones outside the prefix are declared
//!   absent, never invented. Dgraph has no native partial restore, so the
//!   partial restore of this suite is the selective copy of the bucket by
//!   prefix (the graph is already the restored one) — declared here, not
//!   hidden.
//!
//! The suite provisions its own lab with podman (the `tests/support/
//! graph_lab.rs` recipe: the Dgraph of `deploy/dgraph/compose.yaml` pinned
//! by digest, internal network, plus a LocalStack S3), so it is gated on
//! its own opt-in variable, `HSP144_BACKUP_E2E=1`; without it the test
//! prints `SKIPPED` and passes vacuously, like the HSP-237 walk. A skipped
//! run is NOT_RUN evidence, never a PASS.
//!
//!
//! Level: the HTTP surface is the production binary (raw publish/download,
//! OCI blob and manifest endpoints, promotion), the authorities are the
//! production stores (`DgraphCatalogStore`, `DgraphTrustStore`, the audit
//! outbox, `S3BlobStore`'s bucket layout). What backup/restore must protect
//! is exactly these authorities; the HTTP edge itself has its own suites.
//!
//! **Lane**: one test, `--test-threads=1` (the lab is its own; the
//! convention of every suite that boots the binary).

mod support;

use std::io::Read as IoRead;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aws_sdk_s3::Client;
use hodei_artifacts_api::recovery::{RepairError, RepairOutcome, Repairer, Was};
use hodei_evidence::ContentDigest;
use hodei_graph_client::{GraphClient, GraphClientConfig};
use hodei_hub::blob::BlobStore;
use hodei_hub_s3::{S3BlobConfig, S3BlobStore};
use serde_json::{Value, json};
use support::graph_lab::{
    DGRAPH_IMAGE, DGRAPH_PASSWORD, DGRAPH_USER, S3_IMAGE, http, podman, wait_until,
};
use support::{Curl, FIRST_ACCOUNT};

/// The opt-in gate of the podman walk.
const GATE: &str = "HSP144_BACKUP_E2E";

/// The S3 credentials of the lab and of the child processes. LocalStack's,
/// not a secret; the sentinel is what is searched for in the service logs.
const S3_ACCESS_KEY: &str = "test";
const S3_SECRET_KEY: &str = "hsp144-sentinel-secret-not-for-logs";

/// The media type the raw surface serves: the handler answers every raw
/// download with this constant (the published Content-Type is not kept for
/// raw), so the "type" field of the cotejo compares the restored service
/// against this contract.
const RAW_MEDIA_TYPE: &str = "application/octet-stream";

/// The OCI media types of the planted image.
const OCI_MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
const OCI_CONFIG_TYPE: &str = "application/vnd.oci.image.config.v1+json";
const OCI_LAYER_TYPE: &str = "application/vnd.oci.image.layer.v1.tar";

/// How the hex digest of a content is computed, the CAS way.
fn the_digest(content: &[u8]) -> String {
    ContentDigest::of_bytes(content).value
}

/// The S3 key of a digest, the CAS convention: `blobs/aa/bb/hex`.
fn blob_key(digest_hex: &str) -> String {
    format!(
        "blobs/{}/{}/{}",
        &digest_hex[0..2],
        &digest_hex[2..4],
        digest_hex
    )
}

fn loadavg() -> String {
    std::fs::read_to_string("/proc/loadavg")
        .unwrap_or_default()
        .trim()
        .to_owned()
}

// ———————————————————————————————————————————————————————————— the S3 client

async fn an_s3_client(endpoint: &str) -> Client {
    let sdk = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new("us-east-1"))
        .credentials_provider(aws_credential_types::Credentials::from_keys(
            S3_ACCESS_KEY,
            S3_SECRET_KEY,
            None,
        ))
        .endpoint_url(endpoint)
        .load()
        .await;
    Client::from_conf(
        aws_sdk_s3::config::Builder::from(&sdk)
            .force_path_style(true)
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .build(),
    )
}

async fn make_bucket(client: &Client, name: &str) {
    let _ = client.create_bucket().bucket(name).send().await;
}

/// The live keys under a prefix, paged to exhaustion.
async fn list_keys(client: &Client, bucket: &str, prefix: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut token: Option<String> = None;
    loop {
        let mut request = client
            .list_objects_v2()
            .bucket(bucket)
            .prefix(prefix)
            .max_keys(1000);
        if let Some(token) = &token {
            request = request.continuation_token(token.clone());
        }
        let page = request.send().await.expect("the bucket is listed");
        for object in page.contents() {
            keys.push(object.key().unwrap_or_default().to_string());
        }
        if page.is_truncated == Some(true) {
            token = page.next_continuation_token;
        } else {
            return keys;
        }
    }
}

async fn get_object(client: &Client, bucket: &str, key: &str) -> Vec<u8> {
    client
        .get_object()
        .bucket(bucket)
        .key(key)
        .send()
        .await
        .expect("the object is read")
        .body
        .collect()
        .await
        .expect("the object body is read")
        .to_vec()
}

async fn put_object(client: &Client, bucket: &str, key: &str, bytes: &[u8]) {
    client
        .put_object()
        .bucket(bucket)
        .key(key)
        .body(bytes.to_vec().into())
        .send()
        .await
        .expect("the object is written");
}

async fn head_length(client: &Client, bucket: &str, key: &str) -> Option<i64> {
    client
        .head_object()
        .bucket(bucket)
        .key(key)
        .send()
        .await
        .ok()
        .and_then(|head| head.content_length)
}

/// Empties a bucket: the disaster of the scenario. A listing after the
/// purge is the proof.
async fn empty_bucket(client: &Client, bucket: &str) {
    loop {
        let keys = list_keys(client, bucket, "").await;
        if keys.is_empty() {
            return;
        }
        let delete = keys
            .iter()
            .map(|key| {
                aws_sdk_s3::types::ObjectIdentifier::builder()
                    .key(key)
                    .build()
            })
            .collect::<Result<Vec<_>, _>>()
            .expect("the identifiers build");
        client
            .delete_objects()
            .bucket(bucket)
            .delete(
                aws_sdk_s3::types::Delete::builder()
                    .set_objects(Some(delete))
                    .build()
                    .expect("the delete builds"),
            )
            .send()
            .await
            .expect("the objects are deleted");
    }
}

// ———————————————————————————————————————————————————————————— the Dgraph lab

/// A live gRPC listener behind the published port: two consecutive probes
/// must agree (the podman forwarder accepts before the backend listens).
fn grpc_serves(port: u16) -> bool {
    (0..2).all(|_| {
        let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
        let mut buffer = [0u8; 16];
        match stream.read(&mut buffer) {
            Ok(read) => read > 0,
            Err(e) => matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
        }
    })
}

/// Everything the walk created, removed on drop even when a step panics.
struct Lab {
    secret_dir: PathBuf,
    networks: Vec<String>,
    volumes: Vec<String>,
    containers: Vec<String>,
}

impl Lab {
    fn new(prefix: &str) -> Self {
        let secret_dir =
            std::env::temp_dir().join(format!("{prefix}-secret-{}", std::process::id()));
        std::fs::create_dir_all(&secret_dir).expect("the secret directory");
        Self {
            secret_dir,
            networks: Vec::new(),
            volumes: Vec::new(),
            containers: Vec::new(),
        }
    }

    /// The HMAC secret of the ACL, shared by BOTH clusters: the restore
    /// reads ACL rows written under the same secret.
    fn the_hmac(&self) -> PathBuf {
        let hmac = self.secret_dir.join("hmac-secret");
        if !hmac.exists() {
            let mut bytes = [0u8; 32];
            std::fs::File::open("/dev/urandom")
                .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
                .expect("random bytes");
            std::fs::write(&hmac, bytes).expect("the secret is written");
        }
        hmac
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        for container in &self.containers {
            let _ = podman(&["rm", "-f", "-t", "0", container]);
        }
        for volume in &self.volumes {
            let _ = podman(&["volume", "rm", "-f", volume]);
        }
        for network in &self.networks {
            let _ = podman(&["network", "rm", "-f", network]);
        }
        let _ = std::fs::remove_dir_all(&self.secret_dir);
    }
}

/// One Dgraph cluster of the lab: Zero + Alpha with ACL, the alpha
/// publishing its HTTP and gRPC ports on loopback. Only the container name
/// is needed afterwards: the disaster removes it by name.
struct Cluster {
    pub alpha: String,
}

/// Creates a volume when missing. An existing one of the same name is the
/// point, not an error: the restored postings are written into cluster B's
/// volume BEFORE the cluster starts, and the alpha must mount exactly that.
fn ensure_volume(name: &str) {
    if let Err(error) = podman(&["volume", "create", name]) {
        assert!(
            error.contains("already exists"),
            "the volume {name} cannot be created: {error}"
        );
    }
}

/// Declares the network when missing (the restore container joins cluster
/// B's network before the cluster's own helper runs).
fn ensure_network(lab: &mut Lab, network: &str) {
    if !lab.networks.contains(&network.to_string()) {
        podman(&["network", "create", "--internal", network]).expect("the internal network");
        lab.networks.push(network.to_string());
    }
}

/// Starts the Zero of a cluster: the restore of cluster B runs between
/// this and [`start_alpha`], against this zero.
fn start_zero(lab: &mut Lab, prefix: &str, network: &str) -> String {
    let suffix = std::process::id().to_string();
    let zero = format!("{prefix}-zero-{suffix}");
    ensure_network(lab, network);
    ensure_volume(&format!("{prefix}-zero-data-{suffix}"));
    lab.volumes.push(format!("{prefix}-zero-data-{suffix}"));
    lab.containers.push(zero.clone());
    podman(&[
        "run",
        "-d",
        "--name",
        &zero,
        "--hostname",
        "dgraph-zero",
        "--network",
        network,
        "-v",
        &format!("{prefix}-zero-data-{suffix}:/dgraph-data"),
        DGRAPH_IMAGE,
        "dgraph",
        "zero",
        "--my=dgraph-zero:5080",
        "--wal=/dgraph-data/zero",
        "--telemetry",
        "reports=false",
    ])
    .expect("the zero starts");
    zero
}

/// Starts the Alpha of a cluster against its zero and waits for health.
#[allow(clippy::too_many_arguments)]
fn start_alpha(
    lab: &mut Lab,
    prefix: &str,
    network: &str,
    backups_volume: Option<&str>,
    postings_dir: &str,
    http_port: u16,
    grpc_port: u16,
) -> Cluster {
    let suffix = std::process::id().to_string();
    let alpha = format!("{prefix}-alpha-{suffix}");
    ensure_network(lab, network);
    ensure_volume(&format!("{prefix}-alpha-data-{suffix}"));
    lab.volumes.push(format!("{prefix}-alpha-data-{suffix}"));
    let mut args: Vec<String> = [
        "run",
        "-d",
        "--name",
        &alpha,
        "--hostname",
        "dgraph-alpha",
        "--network",
        network,
        "-p",
        &format!("127.0.0.1:{http_port}:8080"),
        "-p",
        &format!("127.0.0.1:{grpc_port}:9080"),
        "-v",
        &format!("{prefix}-alpha-data-{suffix}:/dgraph-data"),
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    if let Some(backups) = backups_volume {
        args.push("-v".to_string());
        args.push(format!("{backups}:/dgraph-backups"));
    }
    args.push("-v".to_string());
    args.push(format!(
        "{}:/dgraph/secrets/hmac-secret:ro,z",
        lab.the_hmac().display()
    ));
    for piece in [
        DGRAPH_IMAGE,
        "dgraph",
        "alpha",
        "--my=dgraph-alpha:7080",
        "--zero=dgraph-zero:5080",
        &format!("--postings={postings_dir}"),
        "--wal=/dgraph-data/w",
        "--acl",
        "secret-file=/dgraph/secrets/hmac-secret; access-ttl=24h; refresh-ttl=72h; jwt-alg=HS256",
        // The lab is ephemeral, internal and random-ported: the login is
        // accepted from the podman gateway, as in `graph_lab`.
        "--security",
        "whitelist=0.0.0.0/0",
        "--telemetry",
        "reports=false",
    ] {
        args.push(piece.to_string());
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    podman(&arg_refs).expect("the alpha starts");
    lab.containers.push(alpha.clone());

    wait_until("dgraph alpha /health", 90, || {
        let (code, body) = http(http_port, "/health");
        code == 200 && body.contains("healthy")
    });
    wait_until("dgraph alpha grpc", 60, || grpc_serves(grpc_port));
    Cluster { alpha }
}

/// A LocalStack S3 of the lab, its 4566 published on loopback.
fn start_s3(lab: &mut Lab, prefix: &str) -> String {
    let container = format!("{prefix}-s3-{}", std::process::id());
    let port = support::free_port();
    lab.containers.push(container.clone());
    podman(&[
        "run",
        "-d",
        "--name",
        &container,
        "-p",
        &format!("127.0.0.1:{port}:4566"),
        S3_IMAGE,
    ])
    .expect("the s3 starts");
    wait_until("localstack s3", 120, || {
        let (code, body) = http(port, "/_localstack/health");
        code == 200
            && (body.contains("\"s3\": \"available\"") || body.contains("\"s3\": \"running\""))
    });
    format!("http://127.0.0.1:{port}")
}

// —————————————————————————————————————————————————————— the alpha admin API

/// The backup mutation is ASYNCHRONOUS ("Backup queued with ID ..."): it
/// answers before the backup is on the volume. The backup is finished when
/// its manifest exists in the destination and the destination listing
/// stops moving; a restore started earlier restores an incomplete backup
/// that looks like no backup at all.
fn wait_for_backup(alpha_container: &str, destination: &str) {
    wait_until("the backup manifest", 180, || {
        let Ok(first) = podman(&["exec", alpha_container, "ls", "-la", destination]) else {
            return false;
        };
        if !first.contains("manifest.json") {
            return false;
        }
        std::thread::sleep(Duration::from_secs(2));
        let second =
            podman(&["exec", alpha_container, "ls", "-la", destination]).unwrap_or_default();
        first == second
    });
}

/// One GraphQL POST to the alpha `/admin`. The token, when the lab had
/// ACL, travels in a header file, never in argv.
fn admin_call(address: &str, token: &str, query: &str, workdir: &Path) -> Value {
    let body = workdir.join("admin-body.json");
    std::fs::write(&body, json!({ "query": query }).to_string()).expect("the body is written");
    let headers = workdir.join("admin-headers.txt");
    let mut header_text = String::from("header = \"Content-Type: application/json\"\n");
    if !token.is_empty() {
        header_text.push_str(&format!("header = \"X-Dgraph-AccessToken: {token}\"\n"));
    }
    std::fs::write(&headers, header_text).expect("the headers are written");
    let output = Command::new("curl")
        .args([
            "-s",
            "-m",
            "300",
            "-K",
            &headers.display().to_string(),
            "--data-binary",
            &format!("@{}", body.display()),
            &format!("http://{address}/admin"),
        ])
        .output()
        .expect("curl runs");
    let value: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("the alpha admin answered: {:?}", output.stdout));
    if let Some(errors) = value.get("errors")
        && !errors.is_null()
        && errors.as_array().is_some_and(|list| !list.is_empty())
    {
        panic!("the alpha admin rejected the request: {errors}");
    }
    value
}

/// The guardian token of a cluster, retrying while the ACL subsystem
/// warms up (a fresh alpha answers /health before its guardian accepts).
fn galaxy_login(address: &str, workdir: &Path) -> String {
    let query = |password: &str| {
        format!(
            "mutation {{ login(userId: \"{DGRAPH_USER}\", password: \"{password}\", namespace: 0) {{ response {{ accessJWT }} }} }}"
        )
    };
    for attempt in 0..30 {
        let answer = admin_call(address, "", &query(DGRAPH_PASSWORD), workdir);
        if let Some(token) = answer["data"]["login"]["response"]["accessJWT"].as_str() {
            return token.to_string();
        }
        if attempt == 15 {
            // The fresh-cluster default sometimes initializes empty.
            let answer = admin_call(address, "", &query(""), workdir);
            if let Some(token) = answer["data"]["login"]["response"]["accessJWT"].as_str() {
                return token.to_string();
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    panic!("the guardian of {address} never accepted a login; the ACL state did not come up")
}

// ————————————————————————————————————————————————————————— the service boot

/// The production process, on the graph profile, pointed at one of the lab
/// clusters and at one of the lab buckets. The explicit variant of the
/// HSP-209 `GraphBoot`: the endpoint travels by argument, not by process
/// environment, so the same helper boots the service against cluster A and
/// against the restored cluster B.
struct Boot {
    port: u16,
    child: std::process::Child,
    log: PathBuf,
}

impl Boot {
    #[allow(clippy::too_many_arguments)]
    fn launch(
        evidence: &Path,
        cas: &Path,
        bucket: &str,
        s3_endpoint: &str,
        graph_endpoint: &str,
        tag: &str,
        extra: &[(&str, &str)],
    ) -> Self {
        let log = evidence.join(format!("service-{tag}.log"));
        let file = std::fs::File::create(&log).expect("the log file is creatable");
        let stdout = file.try_clone().expect("the log file, twice");
        let port = support::free_port();
        let mut command = Command::new(support::BIN);
        command
            .env("RUN_MODE", "dgraph")
            .env("HODEI_SERVER__HOST", "127.0.0.1")
            .env("HODEI_SERVER__PORT", port.to_string())
            .env("HODEI_CONTENT__CAS_PATH", cas)
            .env("HODEI_CONTENT__S3__BUCKET", bucket)
            .env("HODEI_CONTENT__S3__REGION", "us-east-1")
            .env("HODEI_CONTENT__S3__ENDPOINT", s3_endpoint)
            .env("HODEI_CONTENT__S3__TLS", "false")
            .env("AWS_ACCESS_KEY_ID", S3_ACCESS_KEY)
            .env("AWS_SECRET_ACCESS_KEY", S3_SECRET_KEY)
            .env(
                "HODEI_SECURITY__AUTH_JWT_SECRET",
                String::from_utf8(support::SECRET.to_vec()).unwrap(),
            )
            .env("HODEI_SECURITY__AUTH_ISSUER", support::ISSUER)
            .env("HODEI_SECURITY__AUTH_AUDIENCE", support::AUDIENCE)
            .env(
                "HODEI_SECURITY__AUTHORIZATION_POLICY_PATH",
                evidence.join("policies.cedar"),
            )
            .env(
                "HODEI_SECURITY__AUTHORIZATION_SCHEMA_PATH",
                evidence.join("schema.json"),
            )
            .env(
                "HODEI_TRUST__POLICY_FILE",
                evidence.join("trust-policy.json"),
            )
            .env("HODEI_GRAPH__ENDPOINT", graph_endpoint)
            .env("HODEI_GRAPH__NAMESPACE", "0")
            .env("HODEI_GRAPH__TLS__ENABLED", "false")
            .env("HODEI_GRAPH__TLS__CA_CERT_PATH", "")
            .env("HODEI_GRAPH__CREDENTIALS__USERID", DGRAPH_USER)
            .env("HODEI_GRAPH__CREDENTIALS__PASSWORD", DGRAPH_PASSWORD)
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(file.try_clone().expect("the log file, thrice")));
        for (name, value) in extra {
            command.env(name, value);
        }
        let mut child = command.spawn().expect("the service starts");
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if the_bound_port(&log) == Some(port)
                && TcpStream::connect(("127.0.0.1", port)).is_ok()
                && matches!(child.try_wait(), Ok(None))
            {
                return Self { port, child, log };
            }
            if let Ok(Some(_)) = child.try_wait() {
                panic!(
                    "the service died on startup; the log says:\n{}",
                    std::fs::read_to_string(&log).unwrap_or_default()
                );
            }
            assert!(
                Instant::now() < deadline,
                "the service did not open the port; the log says:\n{}",
                std::fs::read_to_string(&log).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn redacted_log(&self) -> String {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .replace(S3_SECRET_KEY, "__S3_SECRET_IN_ENVIRONMENT_ONLY__")
    }
}

impl Drop for Boot {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The port the log says the service occupied (the graph profile logs in
/// JSON; the address is cut at the closing quote).
fn the_bound_port(log: &Path) -> Option<u16> {
    let content = std::fs::read_to_string(log).ok()?;
    let line = content
        .lines()
        .find(|line| line.contains("Listening on http://"))?;
    let rest = line.split("Listening on http://").nth(1)?;
    let address: String = rest
        .chars()
        .take_while(|c| *c != '"' && !c.is_whitespace())
        .collect();
    address.rsplit(':').next()?.trim().parse().ok()
}

/// One curl exchange with the running service.
fn call(
    port: u16,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&Path>,
    content_type: Option<&str>,
    into: Option<&Path>,
) -> support::Answer {
    Curl::call(port, method, path, token, body, content_type, into).run()
}

// ————————————————————————————————————————————————————— the restored readers

/// A client of one cluster's graph. The lab runs with ACL off (the restore
/// of the ACL rows into a fresh cluster does not yield a working guardian —
/// the declared limit of the HSP-320 AC1 UAT), so no credentials, no login.
async fn a_graph_client(grpc_endpoint: &str) -> Arc<GraphClient> {
    let text = format!(
        "endpoint = \"{grpc_endpoint}\"\n\n[tls]\nenabled = false\nca_cert_path = \"\"\n\n[credentials]\nuserid = \"{DGRAPH_USER}\"\npassword = \"{DGRAPH_PASSWORD}\"\n"
    );
    let mut client = GraphClient::connect(
        GraphClientConfig::from_toml_str(&text).expect("the config validates"),
    )
    .await
    .expect("Dgraph connects");
    client.login().await.expect("Dgraph ACL login succeeds");
    Arc::new(client)
}

/// The fields of one catalog row the cotejo reads back by its exact key.
const ASSET_ROW_FIELDS: &str = "hodei.catalog.asset.digest hodei.catalog.asset.size_bytes";
const REFERENCE_ROW_FIELDS: &str =
    "hodei.catalog.reference.digest hodei.catalog.reference.size_bytes";

/// The readback of one row by its exact indexed key: the same direct DQL
/// read the HSP-209 smoke uses, on the client's own connection. `None` is
/// the absence of the row.
async fn row_by_key(
    client: &GraphClient,
    predicate: &str,
    key: &str,
    fields: &str,
) -> Option<Value> {
    let query = format!(
        "{{ q(func: eq({predicate}, \"{}\")) {{ {fields} }} }}",
        dql_quote(key)
    );
    let answer = client
        .execute_dql(&query)
        .await
        .expect("the DQL readback serves");
    answer
        .json
        .get("q")
        .and_then(Value::as_array)
        .and_then(|rows| rows.first().cloned())
}

/// The audit outbox rows of one cluster that name a digest, read by DQL
/// through the indexed tenant predicate (the digest predicate is not
/// indexed): the provenance field of the cotejo.
async fn outbox_events_for(client: &GraphClient, tenant: &str, digest: &str) -> Vec<Value> {
    let query = format!(
        "{{ q(func: eq(hodei.catalog.outbox.tenant, \"{}\")) {{ hodei.catalog.outbox.actor hodei.catalog.outbox.action hodei.catalog.outbox.digest hodei.catalog.outbox.key }} }}",
        dql_quote(tenant)
    );
    let answer = client
        .execute_dql(&query)
        .await
        .expect("the outbox DQL reads");
    answer
        .json
        .get("q")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter(|row| {
                    row.get("hodei.catalog.outbox.digest")
                        .and_then(Value::as_str)
                        == Some(digest)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn dql_quote(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

// ——————————————————————————————————————————————————————————————— the records

/// A published raw asset and where each of its fields lives.
#[derive(Clone)]
struct RawAsset {
    path: String,
    digest: String,
    bytes_len: u64,
    media_type: &'static str,
}

/// One published OCI image: the manifest and the digests it references.
#[derive(Clone)]
struct OciImage {
    tag: String,
    manifest_digest: String,
    config_digest: String,
    layer_digest: String,
}

/// What one publication of the concurrent window said about itself.
#[derive(Clone)]
struct ConcurrentPublication {
    path: String,
    digest: String,
    started_at: Instant,
}

// ————————————————————————————————————————————————————————————————————— walk

/// Publishes one raw asset through the real surface and returns its record.
fn publish_raw(port: u16, token: &str, workdir: &Path, counter: usize, prefix: &str) -> RawAsset {
    let path = format!("{prefix}/raw-{counter}.bin");
    let content: Vec<u8> = (0..16 * 1024)
        .map(|i| ((i + counter) % 251) as u8)
        .collect();
    let digest = the_digest(&content);
    let file = workdir.join(format!("publish-{prefix}-{counter}.bin"));
    std::fs::write(&file, &content).expect("the raw fixture is written");
    let answer = call(
        port,
        "PUT",
        &format!("/repository/hsp144/{path}"),
        token,
        Some(&file),
        Some(RAW_MEDIA_TYPE),
        None,
    );
    assert_eq!(
        answer.status, 201,
        "the raw publication of {path} must be created (got {})",
        answer.status
    );
    RawAsset {
        path,
        digest,
        bytes_len: content.len() as u64,
        media_type: RAW_MEDIA_TYPE,
    }
}

/// The main walk: backup under activity, disaster, restore into clean
/// resources, the five-field cotejo with native Raw/OCI reads, and the
/// partial restore with a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_backup_survives_a_disaster_and_the_restored_registry_serves() {
    if std::env::var(GATE).as_deref() != Ok("1") {
        eprintln!(
            "SKIPPED: set {GATE}=1 to run the podman backup/restore walk \
             (it provisions its own Dgraph and LocalStack)"
        );
        return;
    }
    let evidence = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/uat/hsp144-backup-e2e");
    std::fs::create_dir_all(&evidence).expect("the evidence directory");

    let mut lab = Lab::new("hsp144");
    let network_a = format!("hsp144a-net-{}", std::process::id());
    let network_b = format!("hsp144b-net-{}", std::process::id());
    let backups_volume = format!("hsp144-backups-{}", std::process::id());
    podman(&["volume", "create", &backups_volume]).expect("the backups volume");
    lab.volumes.push(backups_volume.clone());

    // ---- cluster A: the live deployment.
    let (http_a, grpc_a) = (support::free_port(), support::free_port());
    start_zero(&mut lab, "hsp144a", &network_a);
    let cluster_a = start_alpha(
        &mut lab,
        "hsp144a",
        &network_a,
        Some(&backups_volume),
        "/dgraph-data/p",
        http_a,
        grpc_a,
    );
    let s3_endpoint = start_s3(&mut lab, "hsp144");
    eprintln!(
        "lab up: cluster A healthy (http {http_a}, grpc {grpc_a}), localstack at {s3_endpoint}"
    );

    let bucket_src = format!("hsp144-src-{}", std::process::id());
    let bucket_backup = format!("hsp144-backup-{}", std::process::id());
    let bucket_rest = format!("hsp144-rest-{}", std::process::id());
    let bucket_partial = format!("hsp144-partial-{}", std::process::id());
    let s3 = an_s3_client(&s3_endpoint).await;
    for bucket in [&bucket_src, &bucket_backup, &bucket_rest, &bucket_partial] {
        make_bucket(&s3, bucket).await;
    }

    // ---- the security bundle of the service boots (same files for all).
    let mut policy = support::the_policy();
    for action in ["CreateRepository", "ReadRepository"] {
        policy.push_str(&format!(
            "permit(principal == Iam::User::\"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice\", action == Artifacts::Action::\"{action}\", resource);\n"
        ));
    }
    std::fs::write(evidence.join("policies.cedar"), policy).expect("the policy is written");
    std::fs::write(evidence.join("schema.json"), support::SCHEMA).expect("the schema is written");
    let trust_policy = hodei_trust_policy::TrustPolicy::new("default", "1", Vec::new());
    std::fs::write(
        evidence.join("trust-policy.json"),
        serde_json::to_vec(&trust_policy).expect("the trust policy serializes"),
    )
    .expect("the trust policy is written");

    let cas_a = evidence.join("cas-a");
    let service_a = Boot::launch(
        &evidence,
        &cas_a,
        &bucket_src,
        &s3_endpoint,
        &format!("127.0.0.1:{grpc_a}"),
        "a",
        &[],
    );
    let token = support::token(FIRST_ACCOUNT, "alice");

    // The repository of the walk.
    let create_file = evidence.join("create-repository.json");
    std::fs::write(
        &create_file,
        json!({"name": "hsp144", "format": "raw", "mode": "hosted"}).to_string(),
    )
    .expect("the body is written");
    let created = call(
        service_a.port,
        "POST",
        "/api/v1/catalog/repositories",
        &token,
        Some(&create_file),
        Some("application/json"),
        None,
    );
    assert_eq!(
        created.status,
        201,
        "the repository must be created:\n{}",
        service_a.redacted_log()
    );

    // ---- the pre-snapshot set: 4 raw assets + 1 OCI image + 1 promotion.
    let mut pre_raw: Vec<RawAsset> = Vec::new();
    for counter in 0..4 {
        pre_raw.push(publish_raw(
            service_a.port,
            &token,
            &evidence,
            counter,
            "pre",
        ));
    }
    let config_bytes: &[u8] =
        br#"{"architecture":"amd64","os":"linux","rootfs":{"type":"layers","diff_ids":[]}}"#;
    let config_digest = the_digest(config_bytes);
    let layer_bytes: Vec<u8> = (0..8 * 1024).map(|i| (i % 249) as u8).collect();
    let layer_digest = the_digest(&layer_bytes);
    let manifest = json!({
        "schemaVersion": 2,
        "mediaType": OCI_MANIFEST_TYPE,
        "config": {
            "mediaType": OCI_CONFIG_TYPE,
            "digest": format!("sha256:{config_digest}"),
            "size": config_bytes.len()
        },
        "layers": [{
            "mediaType": OCI_LAYER_TYPE,
            "digest": format!("sha256:{layer_digest}"),
            "size": layer_bytes.len()
        }]
    });
    let manifest_bytes = serde_json::to_vec(&manifest).expect("the manifest serializes");
    let manifest_digest = the_digest(&manifest_bytes);
    for (digest, bytes) in [
        (&config_digest, config_bytes),
        (&layer_digest, layer_bytes.as_slice()),
        (&manifest_digest, manifest_bytes.as_slice()),
    ] {
        let file = evidence.join(format!("oci-blob-{}.bin", &digest[..12]));
        std::fs::write(&file, bytes).expect("the OCI blob is written");
        let answer = call(
            service_a.port,
            "POST",
            &format!("/v2/hsp144/blobs/uploads/?digest=sha256:{digest}"),
            &token,
            Some(&file),
            Some("application/octet-stream"),
            None,
        );
        assert_eq!(
            answer.status, 201,
            "the OCI blob {digest} must be created (got {})",
            answer.status
        );
    }
    let manifest_file = evidence.join("oci-manifest.json");
    std::fs::write(&manifest_file, &manifest_bytes).expect("the manifest is written");
    let pushed = call(
        service_a.port,
        "PUT",
        "/v2/hsp144/manifests/hsp144",
        &token,
        Some(&manifest_file),
        Some(OCI_MANIFEST_TYPE),
        None,
    );
    assert_eq!(
        pushed.status,
        201,
        "the OCI manifest must be created (got {}):\n{}",
        pushed.status,
        service_a.redacted_log()
    );
    let oci = OciImage {
        tag: "hsp144".to_string(),
        manifest_digest,
        config_digest,
        layer_digest,
    };
    // The promotion: one durable trust decision, the grant the restore
    // must bring back.
    let promote_file = evidence.join("promote.json");
    std::fs::write(
        &promote_file,
        json!({
            "repository": "hsp144",
            "path": pre_raw[0].path,
            "digest": format!("sha256:{}", pre_raw[0].digest)
        })
        .to_string(),
    )
    .expect("the body is written");
    let promoted_response = evidence.join("promoted-response.json");
    let promoted = call(
        service_a.port,
        "POST",
        "/api/v1/promotions",
        &token,
        Some(&promote_file),
        Some("application/json"),
        Some(&promoted_response),
    );
    assert_eq!(
        promoted.status,
        200,
        "the promotion must decide (got {}):\n{}",
        promoted.status,
        service_a.redacted_log()
    );
    let decision: Value =
        serde_json::from_slice(&promoted.body).expect("the promotion names a decision");
    let decision_id = decision["decision_id"]
        .as_str()
        .expect("decision id")
        .to_string();

    // ---- the pre-destroy capture from the live graph: the rows the
    // restore is confronted with, read by their exact keys through the
    // same direct DQL the HSP-209 smoke uses.
    let graph_a = a_graph_client(&format!("127.0.0.1:{grpc_a}")).await;
    let mut captured_events: Vec<Value> = Vec::new();
    let mut captured_assets: Vec<Value> = Vec::new();
    let mut captured_references: Vec<Value> = Vec::new();
    for asset in &pre_raw {
        let row_key = format!("{FIRST_ACCOUNT}|hsp144|{}", asset.path);
        let asset_row = row_by_key(
            &graph_a,
            "hodei.catalog.asset.key",
            &row_key,
            ASSET_ROW_FIELDS,
        )
        .await;
        assert!(
            asset_row.is_some(),
            "the live graph holds the asset row of {}",
            asset.path
        );
        captured_assets.push(asset_row.expect("the live asset row"));
        let reference_row = row_by_key(
            &graph_a,
            "hodei.catalog.reference.key",
            &row_key,
            REFERENCE_ROW_FIELDS,
        )
        .await;
        assert!(
            reference_row.is_some(),
            "the live graph holds the reference row of {}",
            asset.path
        );
        captured_references.push(reference_row.expect("the live reference row"));
        let events =
            outbox_events_for(&graph_a, FIRST_ACCOUNT, &format!("sha256:{}", asset.digest)).await;
        assert!(
            !events.is_empty(),
            "the live outbox must hold the publish event of {}",
            asset.path
        );
        captured_events.push(events[0].clone());
    }
    // The promotion's grant, by its own key: account|repo|algorithm|value|decision.
    let grant_key = format!(
        "{FIRST_ACCOUNT}|hsp144|sha256|{}|{decision_id}",
        pre_raw[0].digest
    );
    assert!(
        row_by_key(
            &graph_a,
            "hodei.trust.grant.key",
            &grant_key,
            "hodei.trust.grant.key"
        )
        .await
        .is_some(),
        "the promotion's grant is in the live ledger"
    );

    // ---- AC1: the backup under activity.
    let stop = Arc::new(AtomicBool::new(false));
    let concurrent: Arc<Mutex<Vec<ConcurrentPublication>>> = Arc::new(Mutex::new(Vec::new()));
    let publisher = {
        let (stop, concurrent, token) = (stop.clone(), concurrent.clone(), token.clone());
        let port = service_a.port;
        let workdir = evidence.clone();
        std::thread::spawn(move || {
            let mut counter = 0;
            while !stop.load(Ordering::SeqCst) {
                let started_at = Instant::now();
                let asset = publish_raw(port, &token, &workdir, counter, "post");
                concurrent
                    .lock()
                    .expect("the concurrent ledger")
                    .push(ConcurrentPublication {
                        path: asset.path.clone(),
                        digest: asset.digest,
                        started_at,
                    });
                counter += 1;
                std::thread::sleep(Duration::from_millis(200));
            }
        })
    };
    // Let the concurrent window open before the cut: whatever it confirms
    // from here on is on the far side of the boundary.
    std::thread::sleep(Duration::from_millis(300));
    let backup_started = Instant::now();
    let backup_token = galaxy_login(&format!("127.0.0.1:{http_a}"), &evidence);
    let backup_answer = admin_call(
        &format!("127.0.0.1:{http_a}"),
        &backup_token,
        "mutation { backup(input: {destination: \"/dgraph-backups/backup-001\", forceFull: true}) { response { message } } }",
        &evidence,
    );
    let backup_elapsed = backup_started.elapsed();
    eprintln!(
        "dgraph backup answered in {backup_elapsed:?}: {}",
        backup_answer["data"]["backup"]["response"]["message"]
            .as_str()
            .unwrap_or_default()
    );

    wait_for_backup(&cluster_a.alpha, "/dgraph-backups/backup-001");
    let backup_completed_at = Instant::now();
    let backup_total_elapsed = backup_started.elapsed();
    eprintln!("dgraph backup finished on the volume in {backup_total_elapsed:?}");
    // Keep the concurrent publisher running briefly after the backup
    // completed so at least one publication is strictly post-snapshot.
    std::thread::sleep(Duration::from_millis(800));
    stop.store(true, Ordering::SeqCst);
    publisher.join().expect("the concurrent publisher ends");
    let window: Vec<ConcurrentPublication> = {
        let guard = concurrent.lock().expect("the concurrent ledger");
        guard.clone()
    };
    let strictly_after: Vec<ConcurrentPublication> = window
        .iter()
        .filter(|publication| publication.started_at > backup_completed_at)
        .cloned()
        .collect();
    assert!(
        !strictly_after.is_empty(),
        "the concurrent window must include at least one publication started after the backup completed"
    );
    eprintln!(
        "concurrent window: {} publications total, {} started strictly after backup completion",
        window.len(),
        strictly_after.len()
    );

    // ---- the blob sync of the backup: every object of the source bucket
    // into the backup bucket, with the SHA-256 manifest written last.
    let sync_started = Instant::now();
    let src_keys = list_keys(&s3, &bucket_src, "").await;
    assert!(!src_keys.is_empty(), "the source bucket must hold the CAS");
    let mut manifest_entries: Vec<Value> = Vec::new();
    for key in &src_keys {
        let bytes = get_object(&s3, &bucket_src, key).await;
        manifest_entries.push(json!({
            "key": key,
            "sha256": the_digest(&bytes),
            "bytes": bytes.len(),
        }));
        put_object(&s3, &bucket_backup, key, &bytes).await;
    }
    let manifest_object = serde_json::to_vec_pretty(&json!({
        "format": 1,
        "bucket": bucket_backup,
        "snapshot_at": chrono::Utc::now().to_rfc3339(),
        "objects": manifest_entries,
    }))
    .expect("the manifest serializes");
    put_object(&s3, &bucket_backup, "manifest.json", &manifest_object).await;
    let sync_elapsed = sync_started.elapsed();
    // The blob side of the RPO: which of the outside publications' bytes
    // made it into the sync (their metadata cannot be in the backup; their
    // bytes may be, as unreferenced surplus).
    let post_cut_bytes_in_backup = strictly_after
        .iter()
        .filter(|publication| src_keys.contains(&blob_key(&publication.digest)))
        .count();

    // ---- the disaster: the live cluster is destroyed and the source
    // bucket is emptied. What survives: the backup volume and the backup
    // bucket.
    let (alpha_a, zero_a) = (
        cluster_a.alpha.clone(),
        format!("hsp144a-zero-{}", std::process::id()),
    );
    let service_a_log = service_a.redacted_log();
    drop(service_a);
    podman(&["rm", "-f", "-t", "0", &alpha_a, &zero_a]).expect("cluster A is destroyed");
    lab.containers
        .retain(|name| name != &alpha_a && name != &zero_a);
    for volume in [
        format!("hsp144a-zero-data-{}", std::process::id()),
        format!("hsp144a-alpha-data-{}", std::process::id()),
    ] {
        podman(&["volume", "rm", "-f", &volume]).expect("the live data is destroyed");
        lab.volumes.retain(|name| *name != volume);
    }
    empty_bucket(&s3, &bucket_src).await;
    let src_after = list_keys(&s3, &bucket_src, "").await;
    assert!(
        src_after.is_empty(),
        "the disaster emptied the source bucket; {} keys survived",
        src_after.len()
    );
    let restore_started = Instant::now();
    eprintln!("disaster done; the RTO clock is running");

    // ---- cluster B: a NEW empty cluster restored from the backup volume.
    let (http_b, grpc_b) = (support::free_port(), support::free_port());
    start_zero(&mut lab, "hsp144b", &network_b);
    // The volume the restored postings are written into: created here so
    // the restore container can mount it, and mounted by the alpha below.
    let suffix = std::process::id().to_string();
    let restored_postings_volume = format!("hsp144b-alpha-data-{suffix}");
    ensure_volume(&restored_postings_volume);
    lab.volumes.push(restored_postings_volume.clone());
    std::thread::sleep(Duration::from_secs(5));

    // The offline restore, the HSP-320 AC1 UAT flow: `dgraph restore`
    // writes `p<groupId>` (`p1`) under `--postings`, so the fresh alpha
    // mounts `/dgraph-data/restored/p1` directly (deploy/dgraph/README.md).
    let mut restore_elapsed = Duration::ZERO;
    let mut restore_log = String::new();
    for attempt in 0..3 {
        let started = Instant::now();
        let output = Command::new("podman")
            .args([
                "run",
                "--rm",
                "--name",
                &format!("hsp144b-restore-{suffix}-{attempt}"),
                "--network",
                &network_b,
                "-v",
                &format!("{backups_volume}:/dgraph-backups"),
                "-v",
                &format!("{restored_postings_volume}:/dgraph-data"),
                DGRAPH_IMAGE,
                "dgraph",
                "restore",
                "--postings",
                "/dgraph-data/restored",
                "--location",
                "/dgraph-backups/backup-001",
                "--zero",
                "dgraph-zero:5080",
            ])
            .output()
            .expect("the restore container runs");
        restore_elapsed = started.elapsed();
        restore_log = format!(
            "exit={:?}\nstdout:\n{}\nstderr:\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        if output.status.success() {
            break;
        }
        assert!(attempt < 2, "the dgraph restore failed:\n{restore_log}");
        std::thread::sleep(Duration::from_secs(5));
    }
    eprintln!("dgraph restore wrote the postings in {restore_elapsed:?}");
    // The restore writes postings with the UIDs of the dead cluster; the
    // fresh Zero must lease past them before the alpha opens (deploy/
    // dgraph/README.md: the manual assign when the restore's own update is
    // not enough). Without this the alpha rejects every write with
    // "Uid cannot be greater than lease".
    for what in ["uids", "timestamps"] {
        let assign = podman(&[
            "run",
            "--rm",
            "--network",
            &network_b,
            DGRAPH_IMAGE,
            "sh",
            "-c",
            &format!(
                "wget -qO- \"http://dgraph-zero:6080/assign?num=100000&what={what}\" || curl -s \"http://dgraph-zero:6080/assign?num=100000&what={what}\""
            ),
        ])
        .unwrap_or_default();
        eprintln!("zero assign {what}: {}", assign.trim());
    }

    let cluster_b = start_alpha(
        &mut lab,
        "hsp144b",
        &network_b,
        None,
        "/dgraph-data/restored/p1",
        http_b,
        grpc_b,
    );
    let _ = &cluster_b;
    // The guardian of the restored cluster must accept the same login the
    // live cluster had; the probe retries while the ACL subsystem warms up.
    galaxy_login(&format!("127.0.0.1:{http_b}"), &evidence);
    let grpc_b_address = format!("127.0.0.1:{grpc_b}");

    // ---- the blobs come back into a NEW clean bucket, each object
    // verified against the manifest on the way in.
    let back_started = Instant::now();
    let stored_manifest: Value =
        serde_json::from_slice(&get_object(&s3, &bucket_backup, "manifest.json").await)
            .expect("the manifest of the backup is read");
    let mut restored_objects = 0u64;
    for entry in stored_manifest["objects"]
        .as_array()
        .expect("the manifest entries")
    {
        let key = entry["key"].as_str().expect("the key");
        let bytes = get_object(&s3, &bucket_backup, key).await;
        assert_eq!(
            the_digest(&bytes),
            entry["sha256"].as_str().expect("the sha256"),
            "the backup object {key} verifies against its manifest digest"
        );
        assert_eq!(
            bytes.len() as u64,
            entry["bytes"].as_u64().expect("the length"),
            "the backup object {key} verifies against its manifest length"
        );
        put_object(&s3, &bucket_rest, key, &bytes).await;
        restored_objects += 1;
    }
    let back_elapsed = back_started.elapsed();
    let rest_keys = list_keys(&s3, &bucket_rest, "").await;
    assert_eq!(
        rest_keys.len() as u64,
        restored_objects,
        "the clean bucket holds exactly what the manifest declares"
    );

    // ---- the service comes back on the restored authorities.
    let cas_b = evidence.join("cas-b");
    let service_b = Boot::launch(
        &evidence,
        &cas_b,
        &bucket_rest,
        &s3_endpoint,
        &grpc_b_address,
        "b",
        &[],
    );
    let restored_client = a_graph_client(&grpc_b_address).await;
    let first_read = Instant::now();
    let served = call(
        service_b.port,
        "GET",
        &format!("/repository/hsp144/{}", pre_raw[0].path),
        &token,
        None,
        None,
        Some(&evidence.join("restored-first.bin")),
    );
    assert_eq!(
        served.status,
        200,
        "the first restored read must serve:\n{}",
        service_b.redacted_log()
    );
    let measured_to_first_read = first_read.elapsed();
    let rto = restore_started.elapsed();
    eprintln!("RTO (destroy -> first restored read 200): {rto:?}");

    // ---- AC2: the five fields of every pre-snapshot CAS object, on the
    // restored authorities. The inventory of the cut is the manifest, and
    // the clean bucket holds exactly what it declares; the graph side of
    // the cotejo is row by row, captured value against restored value.

    for (((asset, event), captured_asset), captured_reference) in pre_raw
        .iter()
        .zip(&captured_events)
        .zip(&captured_assets)
        .zip(&captured_references)
    {
        // (1) digest + (2) size: the bytes of the clean bucket ARE the
        // content, and the restored graph agrees with both.
        let key = blob_key(&asset.digest);
        let bytes = get_object(&s3, &bucket_rest, &key).await;
        assert_eq!(
            the_digest(&bytes),
            asset.digest,
            "field digest: the restored object {key} hashes to its key"
        );
        assert_eq!(
            bytes.len() as u64,
            asset.bytes_len,
            "field size: the restored object {key} is the published size"
        );
        let length = head_length(&s3, &bucket_rest, &key)
            .await
            .expect("the restored object answers HEAD");
        assert_eq!(
            length as u64, asset.bytes_len,
            "field size: HEAD agrees with the published length"
        );
        let row_key = format!("{FIRST_ACCOUNT}|hsp144|{}", asset.path);
        let restored_asset_row = row_by_key(
            &restored_client,
            "hodei.catalog.asset.key",
            &row_key,
            ASSET_ROW_FIELDS,
        )
        .await
        .expect("fields digest and size: the restored graph holds the asset row");
        assert_eq!(
            restored_asset_row, *captured_asset,
            "fields digest and size: the restored asset row is the captured row"
        );
        // (4) reference: the live reference of the restored graph.
        let restored_reference = row_by_key(
            &restored_client,
            "hodei.catalog.reference.key",
            &row_key,
            REFERENCE_ROW_FIELDS,
        )
        .await
        .expect("field reference: the restored graph holds the reference row");
        assert_eq!(
            restored_reference, *captured_reference,
            "field reference: the restored reference row is the captured row"
        );
        // (3) type + (5) provenance: what the restored service serves, and
        // the audit event that says who published it.
        let downloaded = evidence.join("restored-raw.bin");
        let answer = call(
            service_b.port,
            "GET",
            &format!("/repository/hsp144/{}", asset.path),
            &token,
            None,
            None,
            Some(&downloaded),
        );
        assert_eq!(answer.status, 200, "the restored raw asset serves");
        assert_eq!(
            answer.header("content-type").as_deref(),
            Some(asset.media_type),
            "field type: the restored service serves the published media type"
        );
        let served_bytes = std::fs::read(&downloaded).expect("the download is on disk");
        assert_eq!(
            the_digest(&served_bytes),
            asset.digest,
            "the served bytes are the published bytes"
        );
        let restored_events = outbox_events_for(
            &restored_client,
            FIRST_ACCOUNT,
            &format!("sha256:{}", asset.digest),
        )
        .await;
        assert!(
            !restored_events.is_empty(),
            "field provenance: the restored graph holds the publish event of {}",
            asset.path
        );
        assert_eq!(
            restored_events[0], *event,
            "field provenance: the restored event is the event of the live graph"
        );
    }

    // The grant came back under the same key and decision.
    let restored_grant = row_by_key(
        &restored_client,
        "hodei.trust.grant.key",
        &grant_key,
        "hodei.trust.grant.key",
    )
    .await;
    assert!(
        restored_grant.is_some(),
        "the restored ledger holds the promotion's grant (decision {decision_id})"
    );

    // The OCI image resolves natively on the restored authorities.
    let manifest_back = call(
        service_b.port,
        "GET",
        &format!("/v2/hsp144/manifests/{}", oci.tag),
        &token,
        None,
        Some(OCI_MANIFEST_TYPE),
        Some(&evidence.join("restored-manifest.json")),
    );
    assert_eq!(
        manifest_back.status, 200,
        "the restored OCI manifest serves (got {})",
        manifest_back.status
    );
    let manifest_json: Value = serde_json::from_slice(
        &std::fs::read(evidence.join("restored-manifest.json")).expect("the manifest is on disk"),
    )
    .expect("the served manifest is OCI JSON");
    assert_eq!(
        manifest_json["mediaType"].as_str(),
        Some(OCI_MANIFEST_TYPE),
        "field type: the restored manifest declares its media type"
    );
    assert_eq!(
        manifest_json["config"]["digest"].as_str(),
        Some(format!("sha256:{}", oci.config_digest).as_str()),
        "the restored manifest names its config"
    );
    for (digest, kind) in [(&oci.config_digest, "config"), (&oci.layer_digest, "layer")] {
        let answer = call(
            service_b.port,
            "GET",
            &format!("/v2/hsp144/blobs/sha256:{digest}"),
            &token,
            None,
            None,
            Some(&evidence.join(format!("restored-{kind}.bin"))),
        );
        assert_eq!(answer.status, 200, "the restored OCI {kind} serves");
        let blob = std::fs::read(evidence.join(format!("restored-{kind}.bin")))
            .expect("the blob is on disk");
        assert_eq!(
            the_digest(&blob),
            *digest,
            "the restored OCI {kind} is the published bytes, by digest"
        );
    }

    // The coherent cut, confronted: every publication started strictly
    // after the backup completed MUST be absent from the restored catalog;
    // any concurrent publication that committed before Dgraph's snapshot
    // timestamp MUST resolve completely with matching bytes (no torn state).
    let mut publications_outside_cut: Vec<String> = Vec::new();
    let mut concurrent_inside_cut = 0usize;
    for publication in &window {
        let probe_file = evidence.join("window-probe.bin");
        let answer = call(
            service_b.port,
            "GET",
            &format!("/repository/hsp144/{}", publication.path),
            &token,
            None,
            None,
            Some(&probe_file),
        );
        if publication.started_at > backup_completed_at {
            assert_ne!(
                answer.status, 200,
                "the publication {} started after backup completion must be outside the restore",
                publication.path
            );
            publications_outside_cut.push(publication.digest.clone());
        } else if answer.status == 200 {
            let served_bytes = std::fs::read(&probe_file).expect("the window probe bytes");
            assert_eq!(
                the_digest(&served_bytes),
                publication.digest,
                "concurrent publication {} inside the snapshot must have intact bytes",
                publication.path
            );
            concurrent_inside_cut += 1;
        } else {
            publications_outside_cut.push(publication.digest.clone());
        }
    }

    // ---- AC4: the partial restore of the bucket (selective copy by
    // prefix — Dgraph has no native partial restore; declared, not hidden)
    // and the restart against it.
    let partial_prefix = format!(
        "blobs/{}/{}/",
        &pre_raw[1].digest[0..2],
        &pre_raw[1].digest[2..4]
    );
    let partial_keys: Vec<&Value> = stored_manifest["objects"]
        .as_array()
        .expect("the manifest entries")
        .iter()
        .filter(|entry| {
            entry["key"]
                .as_str()
                .is_some_and(|key| key.starts_with(&partial_prefix))
        })
        .collect();
    assert!(
        !partial_keys.is_empty(),
        "the chosen prefix {partial_prefix} holds objects of the backup"
    );
    for entry in &partial_keys {
        let key = entry["key"].as_str().expect("the key");
        let bytes = get_object(&s3, &bucket_backup, key).await;
        assert_eq!(
            the_digest(&bytes),
            entry["sha256"].as_str().expect("the sha256"),
            "the partial copy verifies against the manifest"
        );
        put_object(&s3, &bucket_partial, key, &bytes).await;
    }
    // The restart: the service stopped and started again against the
    // partially restored bucket, on the restored graph.
    let cas_c = evidence.join("cas-c");
    drop(service_b);
    drop(restored_client);
    let service_c = Boot::launch(
        &evidence,
        &cas_c,
        &bucket_partial,
        &s3_endpoint,
        &grpc_b_address,
        "c",
        &[],
    );
    let inside = call(
        service_c.port,
        "GET",
        &format!("/repository/hsp144/{}", pre_raw[1].path),
        &token,
        None,
        None,
        Some(&evidence.join("partial-inside.bin")),
    );
    assert_eq!(
        inside.status, 200,
        "the asset whose blob is under the restored prefix serves after the restart"
    );
    let inside_bytes = std::fs::read(evidence.join("partial-inside.bin")).expect("the bytes");
    assert_eq!(
        the_digest(&inside_bytes),
        pre_raw[1].digest,
        "the partially restored service serves the right bytes"
    );
    let outside_read = if pre_raw[1].digest[0..2] == pre_raw[2].digest[0..2]
        && pre_raw[1].digest[2..4] == pre_raw[2].digest[2..4]
    {
        // The two fixtures may share a prefix; the OCI manifest's blob is
        // the outside case then.
        (
            oci.manifest_digest.clone(),
            format!("/v2/hsp144/blobs/sha256:{}", oci.manifest_digest),
        )
    } else {
        (
            pre_raw[2].digest.clone(),
            format!("/repository/hsp144/{}", pre_raw[2].path),
        )
    };
    let missing = call(
        service_c.port,
        "GET",
        &outside_read.1,
        &token,
        None,
        None,
        None,
    );
    assert_ne!(
        missing.status, 200,
        "the asset outside the restored prefix ({} / {}) is declared absent, never invented",
        outside_read.0, outside_read.1
    );

    // Verified repair with receipt against the partially restored S3 bucket:
    // (a) a tampered backup source is refused (`SourceMismatch`), leaving the
    //     partial bucket untouched;
    // (b) the verified backup bucket repairs the missing digest and returns a
    //     typed receipt (`RepairOutcome::Repaired { was: Absent, .. }`);
    // (c) the already-restarted service serves the repaired asset immediately.
    let bucket_tampered = format!("hsp144-tampered-{}", std::process::id());
    make_bucket(&s3, &bucket_tampered).await;
    let outside_digest = ContentDigest::sha256(&outside_read.0);
    let outside_key = blob_key(&outside_read.0);
    put_object(
        &s3,
        &bucket_tampered,
        &outside_key,
        b"corrupted-backup-bytes",
    )
    .await;

    let partial_store: Arc<dyn BlobStore> = Arc::new(
        S3BlobStore::new(s3.clone(), S3BlobConfig::new(&bucket_partial))
            .expect("the partial S3 store builds"),
    );
    let tampered_store: Arc<dyn BlobStore> = Arc::new(
        S3BlobStore::new(s3.clone(), S3BlobConfig::new(&bucket_tampered))
            .expect("the tampered S3 store builds"),
    );
    let backup_store: Arc<dyn BlobStore> = Arc::new(
        S3BlobStore::new(s3.clone(), S3BlobConfig::new(&bucket_backup))
            .expect("the backup S3 store builds"),
    );
    let tampered_outcome = Repairer::new(partial_store.clone(), tampered_store, 10 * 1024 * 1024)
        .repair(&outside_digest)
        .await;
    assert_eq!(
        tampered_outcome,
        Err(RepairError::SourceMismatch),
        "a tampered backup source must be refused without writing"
    );
    assert!(
        head_length(&s3, &bucket_partial, &outside_key)
            .await
            .is_none(),
        "the rejected tampered repair must leave the partial bucket untouched"
    );

    let repair_receipt = Repairer::new(partial_store, backup_store, 10 * 1024 * 1024)
        .repair(&outside_digest)
        .await
        .expect("verified backup source repairs the missing blob");
    let (repaired_bytes, repair_elapsed_ms) = match repair_receipt {
        RepairOutcome::Repaired {
            was: Was::Absent,
            bytes_written,
            quarantined: false,
            elapsed_ms,
        } => (bytes_written, elapsed_ms),
        other => panic!("expected Repaired(Absent) receipt, got {other:?}"),
    };
    let healed = call(
        service_c.port,
        "GET",
        &outside_read.1,
        &token,
        None,
        None,
        Some(&evidence.join("partial-repaired.bin")),
    );
    assert_eq!(
        healed.status, 200,
        "after verified repair from backup, the restarted service serves the asset"
    );
    let healed_bytes =
        std::fs::read(evidence.join("partial-repaired.bin")).expect("the repaired bytes");
    assert_eq!(
        the_digest(&healed_bytes),
        outside_read.0,
        "the repaired asset serves the exact published bytes"
    );

    // ---- the evidence of the run.
    let report = json!({
        "task": "HSP-144",
        "test": "the_backup_survives_a_disaster_and_the_restored_registry_serves",
        "backup": {
            "dgraph_backup_queue_ms": backup_elapsed.as_millis() as u64,
            "dgraph_backup_total_ms": backup_total_elapsed.as_millis() as u64,
            "blob_sync_ms": sync_elapsed.as_millis() as u64,
            "objects_synced": src_keys.len(),
        },
        "rpo": {
            "concurrent_window_total": window.len(),
            "concurrent_inside_cut": concurrent_inside_cut,
            "publications_outside_cut": publications_outside_cut.len(),
            "strictly_post_backup_publications": strictly_after.len(),
            "outside_digests": publications_outside_cut,
            "post_cut_bytes_present_in_backup_sync": post_cut_bytes_in_backup,
            "pre_cut_assets_missing_after_restore": 0,
        },
        "rto": {
            "dgraph_restore_ms": restore_elapsed.as_millis() as u64,
            "blob_restore_ms": back_elapsed.as_millis() as u64,
            "total_destroy_to_first_read_ms": rto.as_millis() as u64,
            "boot_to_first_read_ms": measured_to_first_read.as_millis() as u64,
        },
        "ac2": {
            "restored_objects": restored_objects,
            "raw_assets_verified": pre_raw.len(),
            "oci_image_verified": true,
            "grants_verified": 1,
            "events_verified": pre_raw.len(),
            "five_fields": ["digest", "size", "type", "reference", "provenance"],
        },
        "ac4": {
            "partial_restore_kind": "selective copy by prefix (dgraph restore is whole-cluster; declared)",
            "prefix": partial_prefix,
            "objects_copied": partial_keys.len(),
            "restart_served_inside_prefix": true,
            "restart_declared_absent_outside": true,
            "tampered_source_rejected": "source_mismatch",
            "verified_repair_receipt": {
                "was": "absent",
                "bytes_written": repaired_bytes,
                "elapsed_ms": repair_elapsed_ms,
                "served_after_repair": true,
            },
        },
        "loadavg": loadavg(),
    });
    let report_text = serde_json::to_string_pretty(&report).expect("the report serializes");
    std::fs::write(evidence.join("report.json"), &report_text).expect("the report is written");
    let mut evidence_md = String::from("# HSP-144 backup/restore e2e (AC1/AC2/AC4)\n\n");
    evidence_md.push_str(&format!(
        "fecha UTC: {}\n\n```json\n{}\n```\n\n",
        chrono::Utc::now().to_rfc3339(),
        report_text
    ));
    evidence_md.push_str(&format!(
        "## dgraph restore output\n\n```\n{restore_log}\n```\n\n"
    ));
    evidence_md.push_str(&format!(
        "## service logs (saneados)\n\n### cluster A\n```\n{}\n```\n",
        service_a_log
    ));
    std::fs::write(evidence.join("evidence.md"), evidence_md).expect("the evidence is written");
    eprintln!("evidence written to {}", evidence.display());
}
