//! The podman laboratory of the graph profile: a real Dgraph Zero+Alpha
//! (the `deploy/dgraph/compose.yaml` mapping, image pinned by digest, internal
//! network, telemetry off, ACL on) and a LocalStack S3.
//!
//! Shared by `hsp237_profile_external_e2e` (cargo binary) and
//! `hsp308_oci_graph_profile` (the OCI image) so the lab is defined once.
//! Everything created is tagged with `hodei.run_id=<run_id>`, tracked by its
//! immutable container ID, recorded in an ownership manifest consumable by
//! `hodei-home/scripts/lab-doctor.sh --manifest <PATH>`, and removed on drop,
//! even when a step panics.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Dgraph image of `deploy/dgraph/compose.yaml`, pinned by tag and digest.
pub const DGRAPH_IMAGE: &str = "docker.io/dgraph/dgraph:v25.5.1@sha256:f7459f391921c94db78f8205de9b4624210e2396c6b4ef5736838a906a38becb";
/// S3 image of the HSP-138 series.
pub const S3_IMAGE: &str = "docker.io/localstack/localstack:4.14";
/// The ACL guardian of the lab Dgraph (the default of a fresh cluster).
pub const DGRAPH_USER: &str = "groot";
pub const DGRAPH_PASSWORD: &str = "password";
/// Container label key used by `hodei-home/scripts/lab-doctor.sh` for exact ownership.
pub const RUN_ID_LABEL_KEY: &str = "hodei.run_id";

static LAB_RUN_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns true iff `id` matches the strict `[A-Za-z0-9._:-]+` run identifier contract.
pub fn is_valid_run_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// Resolves the run identifier from an optional override (e.g. `HODEI_LAB_RUN_ID`)
/// or generates a unique `hodei-lab-<prefix>-<pid>-<nanos>-<seq>` identifier.
pub fn resolve_run_id(prefix: &str, env_run_id: Option<&str>) -> Result<String, String> {
    if let Some(raw) = env_run_id {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if !is_valid_run_id(trimmed) {
                return Err(format!(
                    "invalid HODEI_LAB_RUN_ID '{trimmed}': expected [A-Za-z0-9._:-]+"
                ));
            }
            return Ok(trimmed.to_string());
        }
    }
    let safe_prefix: String = prefix
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-') {
                b as char
            } else {
                '-'
            }
        })
        .collect();
    let safe_prefix = if safe_prefix.is_empty() {
        "lab".to_string()
    } else {
        safe_prefix
    };
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = LAB_RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    Ok(format!("hodei-lab-{safe_prefix}-{pid}-{nanos}-{seq}"))
}

/// Parses field 22 (`starttime` in clock ticks) from Linux `/proc/<pid>/stat`.
///
/// Field 2 is `(<comm>)` which may contain spaces or parentheses, so we anchor
/// at the last `)` and take index 19 (field 3 is index 0, field 22 is index 19).
pub fn parse_proc_stat_start_ticks(stat: &str) -> Option<u64> {
    let (_, after_comm) = stat.rsplit_once(')')?;
    after_comm.split_whitespace().nth(19)?.parse::<u64>().ok()
}

/// Returns the current process `starttime` in clock ticks from `/proc/self/stat`.
pub fn current_process_start_ticks() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    parse_proc_stat_start_ticks(&stat)
}

/// Extracts and validates an immutable 12-64 hex container ID from `podman run -d` stdout.
pub fn parse_immutable_container_id(stdout: &str) -> Result<String, String> {
    let candidate = stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| "podman run -d returned empty stdout; expected container ID".to_string())?;
    if (12..=64).contains(&candidate.len()) && candidate.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(candidate.to_ascii_lowercase())
    } else {
        Err(format!(
            "podman run -d did not return an immutable 12-64 hex container ID: {candidate:?}"
        ))
    }
}

/// Run `podman` with the default (rootless) store; stdout on success.
pub fn podman(args: &[&str]) -> Result<String, String> {
    let out = Command::new("podman")
        .args(args)
        .output()
        .map_err(|error| format!("podman is not available: {error}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "podman {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

/// One `curl` GET; returns the status code and the body.
pub fn http(port: u16, path: &str) -> (u16, String) {
    let out = Command::new("curl")
        .args([
            "-s",
            "-m",
            "10",
            "-w",
            "\n%{http_code}",
            &format!("http://127.0.0.1:{port}{path}"),
        ])
        .output()
        .expect("curl runs");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let (body, code) = text.rsplit_once('\n').unwrap_or(("", "0"));
    (code.trim().parse().unwrap_or(0), body.to_string())
}

/// True when something behind the published gRPC port keeps the connection
/// open. The podman port forwarder accepts connections even when the backend
/// is not listening yet and then closes them, so a bare `connect` proves
/// nothing: a live gRPC server sends its HTTP/2 SETTINGS frame (or stays
/// silent), a dead backend reads EOF or a reset right away. Two consecutive
/// probes must agree.
fn grpc_listener_serves(port: u16) -> bool {
    use std::io::Read;
    use std::net::TcpStream;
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

pub fn wait_until(what: &str, seconds: u64, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    panic!("timed out waiting for {what}");
}

/// Everything created for the run; removed on drop even if a step panics.
pub struct Lab {
    /// Prefix of every resource name (`hsp237`, `hodei-hsp308`, ...).
    pub prefix: String,
    pub suffix: String,
    /// Unique, validated ownership run identifier (`[A-Za-z0-9._:-]+`).
    pub run_id: String,
    pub network: String,
    pub volumes: Vec<String>,
    /// Immutable container IDs (12-64 hex) tracked for deterministic Drop and manifest cleanup.
    pub containers: Vec<String>,
    pub secret_dir: PathBuf,
    /// Ownership manifest path consumable by `hodei-home/scripts/lab-doctor.sh --manifest`.
    pub manifest_path: PathBuf,
    manifest_managed_by_lab: bool,
    network_created: bool,
}

impl Lab {
    pub fn new(prefix: &str) -> Self {
        let env_run_id = std::env::var("HODEI_LAB_RUN_ID").ok();
        let run_id = resolve_run_id(prefix, env_run_id.as_deref())
            .expect("HODEI_LAB_RUN_ID must match [A-Za-z0-9._:-]+");
        let manifest_override = std::env::var("HODEI_LAB_MANIFEST_PATH")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self::with_ownership(prefix, run_id, manifest_override)
    }

    /// Construct a `Lab` with explicit `run_id` and optional manifest path override.
    pub fn with_ownership(
        prefix: &str,
        run_id: String,
        manifest_override: Option<PathBuf>,
    ) -> Self {
        assert!(
            is_valid_run_id(&run_id),
            "invalid lab run_id '{run_id}': expected [A-Za-z0-9._:-]+"
        );
        let suffix = format!("{}", std::process::id());
        let secret_dir = std::env::temp_dir().join(format!("{prefix}-lab-{run_id}"));
        let (manifest_path, manifest_managed_by_lab) = match manifest_override {
            Some(path) => (path, false),
            None => (secret_dir.join("lab-manifest.txt"), true),
        };
        let lab = Self {
            network: format!("{prefix}-net-{suffix}"),
            prefix: prefix.to_string(),
            suffix,
            run_id,
            volumes: Vec::new(),
            containers: Vec::new(),
            secret_dir,
            manifest_path,
            manifest_managed_by_lab,
            network_created: false,
        };
        lab.write_manifest()
            .expect("initial lab ownership manifest is written");
        lab
    }

    /// Returns the `--label` key=value argument passed to `podman run -d`.
    pub fn run_id_label_arg(&self) -> String {
        format!("{RUN_ID_LABEL_KEY}={}", self.run_id)
    }

    /// Renders the ownership manifest in the exact format consumed by `lab-doctor.sh --manifest`.
    pub fn render_manifest(&self) -> String {
        let mut out = String::new();
        out.push_str(
            "# Hodei lab ownership manifest (consumable by hodei-home/scripts/lab-doctor.sh --manifest)\n",
        );
        let _ = writeln!(out, "run_id={}", self.run_id);
        let pid = std::process::id();
        if let Some(ticks) = current_process_start_ticks() {
            let _ = writeln!(out, "pid={pid} start_ticks={ticks}");
        } else {
            let _ = writeln!(out, "pid={pid}");
        }
        for cid in &self.containers {
            let _ = writeln!(out, "container_id={cid}");
        }
        out
    }

    /// Atomically writes the ownership manifest to `self.manifest_path`.
    pub fn write_manifest(&self) -> std::io::Result<()> {
        if let Some(parent) = self.manifest_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let content = self.render_manifest();
        let tmp_path = self.manifest_path.with_extension("tmp");
        if std::fs::write(&tmp_path, &content).is_ok()
            && std::fs::rename(&tmp_path, &self.manifest_path).is_ok()
        {
            return Ok(());
        }
        let _ = std::fs::remove_file(&tmp_path);
        std::fs::write(&self.manifest_path, content)
    }

    /// Validates and records an immutable container ID and flushes the ownership manifest.
    pub fn record_container_id(&mut self, container_id: String) {
        let normalized = parse_immutable_container_id(&container_id)
            .expect("container ID must be immutable 12-64 hex");
        self.containers.push(normalized);
        self.write_manifest()
            .expect("lab ownership manifest is updated");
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
        if self.network_created {
            let _ = podman(&["network", "rm", "-f", &self.network]);
        }
        if self.manifest_managed_by_lab {
            let _ = std::fs::remove_file(&self.manifest_path);
        }
        let _ = std::fs::remove_dir_all(&self.secret_dir);
    }
}

/// A running Dgraph lab.
pub struct Dgraph {
    /// Immutable container ID of the alpha (to stop and start it).
    pub alpha: String,
    pub http_port: u16,
    pub grpc_port: u16,
}

/// A running S3 lab.
pub struct S3 {
    /// Immutable container ID of LocalStack S3.
    pub container: String,
    pub port: u16,
    pub endpoint: String,
}

/// Start Zero and Alpha (ACL on) and wait for the alpha to be healthy.
pub fn start_dgraph(lab: &mut Lab) -> Dgraph {
    let (prefix, suffix) = (lab.prefix.clone(), lab.suffix.clone());
    let run_id_label = lab.run_id_label_arg();
    std::fs::create_dir_all(&lab.secret_dir).unwrap();
    let hmac = lab.secret_dir.join("hmac-secret");
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .expect("random bytes");
    std::fs::write(&hmac, bytes).unwrap();
    podman(&["network", "create", "--internal", &lab.network]).expect("the internal network");
    lab.network_created = true;
    let zero = format!("{prefix}-zero-{suffix}");
    let alpha = format!("{prefix}-alpha-{suffix}");
    for name in ["zero", "alpha"] {
        let volume = format!("{prefix}-{name}-data-{suffix}");
        podman(&["volume", "create", &volume]).expect("the volume");
        lab.volumes.push(volume);
    }
    let http_port = super::free_port();
    let grpc_port = super::free_port();
    let zero_out = podman(&[
        "run",
        "-d",
        "--name",
        &zero,
        "--label",
        &run_id_label,
        "--hostname",
        "dgraph-zero",
        "--network",
        &lab.network,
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
    .expect("zero starts");
    let zero_id = parse_immutable_container_id(&zero_out).expect("zero immutable container ID");
    lab.record_container_id(zero_id);

    let alpha_out = podman(&[
        "run",
        "-d",
        "--name",
        &alpha,
        "--label",
        &run_id_label,
        "--hostname",
        "dgraph-alpha",
        "--network",
        &lab.network,
        "-p",
        &format!("127.0.0.1:{http_port}:8080"),
        "-p",
        &format!("127.0.0.1:{grpc_port}:9080"),
        "-v",
        &format!("{prefix}-alpha-data-{suffix}:/dgraph-data"),
        "-v",
        &format!("{}:/dgraph/secrets/hmac-secret:ro,z", hmac.display()),
        DGRAPH_IMAGE,
        "dgraph",
        "alpha",
        "--my=dgraph-alpha:7080",
        "--zero=dgraph-zero:5080",
        "--postings=/dgraph-data/p",
        "--wal=/dgraph-data/w",
        "--acl",
        "secret-file=/dgraph/secrets/hmac-secret; access-ttl=24h; refresh-ttl=72h; jwt-alg=HS256",
        // The login is only accepted from loopback by default; the host
        // reaches the published port through the podman gateway, so the lab
        // (ephemeral, internal network, random port) whitelists every source.
        "--security",
        "whitelist=0.0.0.0/0",
        "--telemetry",
        "reports=false",
    ])
    .expect("alpha starts");
    let alpha_id = parse_immutable_container_id(&alpha_out).expect("alpha immutable container ID");
    lab.record_container_id(alpha_id.clone());

    wait_until("dgraph alpha /health", 90, || {
        let (code, body) = http(http_port, "/health");
        code == 200 && body.contains("healthy")
    });
    // `/health` can answer before the gRPC listener serves; the service
    // bootstrap connects over gRPC, so wait for that listener too.
    wait_until("dgraph alpha grpc", 60, || grpc_listener_serves(grpc_port));
    Dgraph {
        alpha: alpha_id,
        http_port,
        grpc_port,
    }
}

/// Start LocalStack and wait until its S3 is available.
pub fn start_s3(lab: &mut Lab) -> S3 {
    let container = format!("{}-s3-{}", lab.prefix, lab.suffix);
    let run_id_label = lab.run_id_label_arg();
    let port = super::free_port();
    let s3_out = podman(&[
        "run",
        "-d",
        "--name",
        &container,
        "--label",
        &run_id_label,
        "-p",
        &format!("127.0.0.1:{port}:4566"),
        S3_IMAGE,
    ])
    .expect("s3 starts");
    let s3_id = parse_immutable_container_id(&s3_out).expect("s3 immutable container ID");
    lab.record_container_id(s3_id.clone());
    let s3 = S3 {
        container: s3_id,
        port,
        endpoint: format!("http://127.0.0.1:{port}"),
    };
    s3.wait_available();
    s3
}

impl S3 {
    /// Wait until LocalStack reports its S3 as available (also after a restart).
    pub fn wait_available(&self) {
        wait_until("localstack s3", 120, || {
            let (code, body) = http(self.port, "/_localstack/health");
            code == 200
                && (body.contains("\"s3\": \"available\"") || body.contains("\"s3\": \"running\""))
        });
    }

    /// Create a bucket (LocalStack is in-memory: recreate it after a restart).
    pub async fn make_bucket(&self, bucket: &str) {
        let sdk = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new("us-east-1"))
            .credentials_provider(aws_credential_types::Credentials::from_keys(
                "test", "test", None,
            ))
            .endpoint_url(self.endpoint.clone())
            .load()
            .await;
        let client = aws_sdk_s3::Client::from_conf(
            aws_sdk_s3::config::Builder::from(&sdk)
                .force_path_style(true)
                .build(),
        );
        client
            .create_bucket()
            .bucket(bucket)
            .send()
            .await
            .expect("the bucket is created");
    }
}
