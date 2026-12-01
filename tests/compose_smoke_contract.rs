//! Contract of the helpers behind `scripts/compose-smoke.sh` (HSP-273).
//!
//! The smoke itself needs Podman and a built image, so it cannot be a unit
//! test. What can be checked everywhere is the logic it delegates:
//!
//! 1. the credential scanner flags a known secret literal, including lines
//!    with `${...}` defaults and short literals, and never touches the real
//!    compose files (the injections go into temporary copies);
//! 2. the failure classifier tells an unreachable backend (connectivity) from
//!    a backend the API does not support, using the real messages of the API;
//! 3. the smoke script actually uses both helpers.

mod support;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use support::graph_lab::{
    Lab, current_process_start_ticks, is_valid_run_id, parse_immutable_container_id,
    parse_proc_stat_start_ticks, resolve_run_id,
};

const COMPOSE_FILES: &[&str] = &[
    "compose.yaml",
    "compose.external.yaml",
    "compose.env.example",
];

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Runs the scanner on `files`; returns (exit code, stdout).
fn scan(files: &[&Path]) -> (Option<i32>, String) {
    let output = Command::new("python3")
        .arg("-I")
        .arg(root().join("scripts/compose-scan-secrets.py"))
        .args(files)
        .output()
        .expect("python3 runs the scanner");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

/// Copies the real compose file to a temporary directory and appends `extra`.
fn tampered_copy(directory: &Path, name: &str, extra: &str) -> PathBuf {
    let mut content = fs::read_to_string(root().join(name)).expect("the compose file is readable");
    content.push_str(extra);
    let path = directory.join(name);
    fs::write(&path, content).expect("the copy is written");
    path
}

#[test]
fn the_shipped_compose_files_carry_no_credential_literal() {
    let files: Vec<PathBuf> = COMPOSE_FILES.iter().map(|name| root().join(name)).collect();
    let refs: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
    let (code, stdout) = scan(&refs);
    assert_eq!(code, Some(0), "unexpected findings: {stdout}");
}

#[test]
fn a_known_secret_literal_fails_the_scan_in_every_shape() {
    let injections: &[(&str, &str, &str)] = &[
        (
            "compose.yaml",
            "\n      GARAGE_RPC_SECRET: 0123456789abcdef0123\n",
            "long literal",
        ),
        (
            "compose.yaml",
            "\n      GARAGE_ADMIN_TOKEN: abc\n",
            "short literal",
        ),
        (
            "compose.external.yaml",
            "\n      AWS_SECRET_ACCESS_KEY: ${AWS_SECRET_ACCESS_KEY:-hunter2hunter2}\n",
            "literal default inside ${...}",
        ),
        (
            "compose.external.yaml",
            "\n      AWS_ACCESS_KEY_ID: ${AWS_ACCESS_KEY_ID:-xy}\n",
            "short literal default inside ${...}",
        ),
        (
            "compose.yaml",
            "\n      - AWS_SECRET_ACCESS_KEY=\"s3cr3t\"\n",
            "quoted list item",
        ),
        (
            "compose.env.example",
            "\nGARAGE_RPC_SECRET=deadbeef\n",
            "env example literal",
        ),
    ];
    for (file, extra, label) in injections {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let copy = tampered_copy(directory.path(), file, extra);
        let (code, stdout) = scan(&[copy.as_path()]);
        assert_eq!(
            code,
            Some(1),
            "{label} was not detected in {file}: {stdout}"
        );
        assert!(
            !stdout.contains("hunter2")
                && !stdout.contains("s3cr3t")
                && !stdout.contains("deadbeef"),
            "the scanner must not print the secret value: {stdout}"
        );
    }
}

#[test]
fn pure_references_and_comments_do_not_trip_the_scan() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let copy = tampered_copy(
        directory.path(),
        "compose.yaml",
        "\n      # GARAGE_RPC_SECRET: commented-out-literal\n      \
         GARAGE_ADMIN_TOKEN: ${GARAGE_ADMIN_TOKEN:?set it}\n      \
         AWS_SECRET_ACCESS_KEY: ${AWS_SECRET_ACCESS_KEY}\n      \
         GARAGE_RPC_SECRET_FILE: /run/secrets/rpc\n",
    );
    let (code, stdout) = scan(&[copy.as_path()]);
    assert_eq!(code, Some(0), "references must pass: {stdout}");
}

fn classify(log: &str) -> String {
    let mut child = Command::new("bash")
        .arg(root().join("scripts/compose-classify-failure.sh"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("the classifier starts");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(log.as_bytes())
        .expect("the log is written");
    let output = child.wait_with_output().expect("the classifier finishes");
    assert!(output.status.success(), "the classifier must exit 0");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// What the API prints when it rejects a `db_type` that is not the graph.
const UNSUPPORTED_LOG: &str = "Configuration error: Unsupported database type 'rocksdb'. \
Only 'dgraph' is supported: the graph declared in [graph] is the single authority of the metadata. \
Please set HODEI_DATABASE__DB_TYPE to 'dgraph'\n\
Configuration files read: config/default.toml, config/dgraph.toml.\n";

/// What the API printed (observed with Podman) when the S3 endpoint was down.
const CONNECTIVITY_LOG: &str = "Bootstrap failed: Failed to initialize namespace/database: \
the content bucket \"b\" cannot be used: DispatchFailure(ConnectError(\"tcp connect error\", \
127.0.0.1:1, Os { code: 111, kind: ConnectionRefused, message: \"Connection refused\" }))\n";

#[test]
fn a_down_backend_and_an_unsupported_backend_are_told_apart() {
    assert_eq!(classify(UNSUPPORTED_LOG), "unsupported-backend");
    assert_eq!(classify(CONNECTIVITY_LOG), "connectivity");
    assert_eq!(classify("starting up\nsomething else broke\n"), "unknown");
    // A rejected configuration is the root cause even if a later line mentions a refused connection.
    let both = format!("{CONNECTIVITY_LOG}{UNSUPPORTED_LOG}");
    assert_eq!(classify(&both), "unsupported-backend");
}

#[test]
fn the_smoke_tells_a_rejected_profile_from_a_backend_that_is_down() {
    let script = fs::read_to_string(root().join("scripts/compose-smoke.sh"))
        .expect("the smoke script is readable");
    assert!(
        script.contains("compose-scan-secrets.py"),
        "the smoke must use the scanner"
    );
    assert!(
        script.contains("compose-classify-failure.sh"),
        "the smoke must use the classifier"
    );
    assert!(
        script.contains(r#"[ "$CLASS" != "unsupported-backend" ]"#),
        "the graph profile case must assert that the profile was accepted, so a rejected \
         configuration cannot pass as a backend that is merely down"
    );
}

#[test]
fn both_compose_files_wire_the_signing_key_without_a_literal_secret() {
    for name in ["compose.yaml", "compose.external.yaml"] {
        let text = fs::read_to_string(root().join(name)).expect("the compose file is readable");
        assert!(
            text.contains("${HODEI_SIGNING_KEY_FILE:?"),
            "{name} must require the key file, with no default: a default would be a shared key"
        );
        assert!(
            text.contains("HODEI_SIGNING__KEYS__0__SECRET_FILE: /run/secrets/hodei-signing-key"),
            "{name} must hand the key to the service as a file"
        );
        assert!(
            text.contains(":/run/secrets/hodei-signing-key:ro"),
            "{name} must mount the key read-only"
        );
        assert!(
            !text.contains("HODEI_SIGNING__KEYS__0__SECRET:"),
            "{name} must never carry the secret itself"
        );
    }
}

#[test]
fn the_smoke_generates_an_ephemeral_signing_key() {
    let script = fs::read_to_string(root().join("scripts/compose-smoke.sh"))
        .expect("the smoke script is readable");
    assert!(
        script.contains("export HODEI_SIGNING_KEY_FILE=")
            && script.contains("openssl rand -hex 32"),
        "the smoke must generate its own key, not ship one"
    );
}

#[test]
fn graph_lab_validates_run_id_and_immutable_container_ids() {
    assert!(is_valid_run_id("run-a"));
    assert!(is_valid_run_id("hsp347:ci_1.0-alpha"));
    assert!(!is_valid_run_id(""));
    assert!(!is_valid_run_id("run a"));
    assert!(!is_valid_run_id("run*"));
    assert!(!is_valid_run_id("../escape"));

    assert_eq!(
        resolve_run_id("hsp237", Some("run-a")).expect("valid override"),
        "run-a"
    );
    assert!(resolve_run_id("hsp237", Some("bad id")).is_err());

    let generated_a = resolve_run_id("hsp237", None).expect("generated run_id a");
    let generated_b = resolve_run_id("hsp237", None).expect("generated run_id b");
    assert!(is_valid_run_id(&generated_a));
    assert!(is_valid_run_id(&generated_b));
    assert_ne!(generated_a, generated_b);

    let full_id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    assert_eq!(
        parse_immutable_container_id(&format!("Trying to pull image...\n  {full_id}\n"))
            .expect("parses last hex line"),
        full_id
    );
    assert_eq!(
        parse_immutable_container_id("ABCDEF012345").expect("accepts 12-hex ID"),
        "abcdef012345"
    );
    assert!(parse_immutable_container_id("hsp237-alpha-12345").is_err());
    assert!(parse_immutable_container_id("deadbeef").is_err());
    assert!(parse_immutable_container_id("   \n  ").is_err());

    let fake_stat = "4321 (my (lab) proc) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 987654321 0 0\n";
    assert_eq!(parse_proc_stat_start_ticks(fake_stat), Some(987_654_321));
    #[cfg(target_os = "linux")]
    assert!(current_process_start_ticks().is_some_and(|ticks| ticks > 0));
}

#[test]
fn graph_lab_emits_lab_doctor_manifest_and_cleans_temp_manifest_on_drop() {
    let cid_zero = "000000000000000000000000000000000000000000000000000000000000a001";
    let cid_alpha = "000000000000000000000000000000000000000000000000000000000000a002";

    // Managed temporary manifest is written and removed on Drop.
    let managed_path = {
        let mut lab = Lab::with_ownership("hsp347-test", "run-a".to_string(), None);
        assert_eq!(lab.run_id_label_arg(), "hodei.run_id=run-a");
        lab.record_container_id(cid_zero.to_string());
        lab.record_container_id(cid_alpha.to_string());
        let manifest_text =
            fs::read_to_string(&lab.manifest_path).expect("managed manifest is readable");
        assert!(manifest_text.contains("run_id=run-a\n"));
        assert!(
            manifest_text.contains(&format!("pid={} start_ticks=", std::process::id())),
            "expected pid + start_ticks line in manifest:\n{manifest_text}"
        );
        assert!(manifest_text.contains(&format!("container_id={cid_zero}\n")));
        assert!(manifest_text.contains(&format!("container_id={cid_alpha}\n")));
        // Clear containers before Drop so Drop does not invoke podman on synthetic IDs.
        lab.containers.clear();
        lab.manifest_path.clone()
    };
    assert!(
        !managed_path.exists(),
        "managed temporary manifest must be removed on Drop"
    );

    // Caller-provided manifest path is preserved on Drop.
    let external_dir = tempfile::tempdir().expect("temp dir");
    let external_manifest = external_dir.path().join("external-manifest.txt");
    {
        let mut lab = Lab::with_ownership(
            "hsp347-ext",
            "run-ab".to_string(),
            Some(external_manifest.clone()),
        );
        lab.record_container_id(cid_zero.to_string());
        lab.containers.clear();
    }
    let ext_text =
        fs::read_to_string(&external_manifest).expect("external manifest remains after Drop");
    assert!(ext_text.contains("run_id=run-ab\n"));
    assert!(ext_text.contains(&format!("container_id={cid_zero}\n")));
}

#[test]
fn dgraph_it_gate_records_run_id_and_manifest_while_preserving_status_contract() {
    let script = root().join("scripts/dgraph-it-gate.sh");

    // NOT_RUN case: HODEI_GRAPH_IT_ENDPOINT unset
    let dir_not_run = tempfile::tempdir().expect("temp dir");
    let out_not_run = Command::new("bash")
        .arg(&script)
        .current_dir(dir_not_run.path())
        .env_remove("HODEI_GRAPH_IT_ENDPOINT")
        .env("HODEI_LAB_RUN_ID", "run-a")
        .env("HODEI_LAB_MANIFEST_PATH", "/tmp/hodei-run-a.manifest")
        .output()
        .expect("dgraph-it-gate runs");
    assert!(out_not_run.status.success());
    let status_not_run =
        fs::read_to_string(dir_not_run.path().join("target/uat/dgraph-it-status.txt"))
            .expect("status file written");
    assert!(status_not_run.starts_with("NOT_RUN: HODEI_GRAPH_IT_ENDPOINT is not set."));
    assert!(status_not_run.contains("HODEI_LAB_RUN_ID=run-a\n"));
    assert!(status_not_run.contains("HODEI_LAB_MANIFEST_PATH=/tmp/hodei-run-a.manifest\n"));

    // RUN case: HODEI_GRAPH_IT_ENDPOINT set
    let dir_run = tempfile::tempdir().expect("temp dir");
    let out_run = Command::new("bash")
        .arg(&script)
        .current_dir(dir_run.path())
        .env("HODEI_GRAPH_IT_ENDPOINT", "127.0.0.1:9080")
        .env("HODEI_LAB_RUN_ID", "run-ab")
        .env("HODEI_LAB_MANIFEST_PATH", "/tmp/hodei-run-ab.manifest")
        .output()
        .expect("dgraph-it-gate runs");
    assert!(out_run.status.success());
    let status_run = fs::read_to_string(dir_run.path().join("target/uat/dgraph-it-status.txt"))
        .expect("status file written");
    assert!(status_run.starts_with("RUN: the *_it targets run against 127.0.0.1:9080"));
    assert!(!status_run.contains("NOT_RUN:"));
    assert!(status_run.contains("HODEI_LAB_RUN_ID=run-ab\n"));
    assert!(status_run.contains("HODEI_LAB_MANIFEST_PATH=/tmp/hodei-run-ab.manifest\n"));

    // Invalid HODEI_LAB_RUN_ID fails closed (exit 2)
    let dir_bad = tempfile::tempdir().expect("temp dir");
    let out_bad = Command::new("bash")
        .arg(&script)
        .current_dir(dir_bad.path())
        .env("HODEI_GRAPH_IT_ENDPOINT", "127.0.0.1:9080")
        .env("HODEI_LAB_RUN_ID", "bad run id")
        .output()
        .expect("dgraph-it-gate runs");
    assert_eq!(out_bad.status.code(), Some(2));
}
