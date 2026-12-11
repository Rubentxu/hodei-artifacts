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
    Lab, current_process_start_ticks, derive_exclusive_manifest_path, generate_unique_run_id,
    is_valid_run_id, parse_immutable_container_id, parse_proc_stat_start_ticks,
    resolve_lab_manifest_path, resolve_run_id,
};

const COMPOSE_FILES: &[&str] = &[
    "compose.yaml",
    "compose.external.yaml",
    "compose.env.example",
];

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// These fixtures record synthetic resource IDs, never real containers.
/// Clear them before Lab::drop even during assertion unwinding: a unit
/// contract must never ask Podman to remove a resource it did not create.
struct ManifestOnlyLab(Lab);

impl std::ops::Deref for ManifestOnlyLab {
    type Target = Lab;
    fn deref(&self) -> &Lab {
        &self.0
    }
}

impl std::ops::DerefMut for ManifestOnlyLab {
    fn deref_mut(&mut self) -> &mut Lab {
        &mut self.0
    }
}

impl Drop for ManifestOnlyLab {
    fn drop(&mut self) {
        self.0.containers.clear();
        self.0.volumes.clear();
    }
}

/// Override inherited pipeline context ONLY for the fixture's child process.
/// Real gates retain their HODEI_UAT_ROOT contract. No global env mutation.
fn isolate_gate_fixture(command: &mut Command, sandbox: &Path) {
    let tmp = sandbox.join("tmp");
    fs::create_dir_all(&tmp).expect("fixture temporary root");
    command
        .current_dir(sandbox)
        .env("TMPDIR", &tmp)
        .env("HODEI_UAT_ROOT", sandbox.join("target/uat"))
        .env("HODEI_UAT_RUN_ID", "fixture-uat")
        .env_remove("HODEI_GRAPH_IT_ENDPOINT")
        .env_remove("HODEI_LAB_RUN_ID")
        .env_remove("HODEI_LAB_MANIFEST_DIR")
        .env_remove("HODEI_LAB_MANIFEST_PATH")
        .env("HODEI_PACKSLIP_TOOLCHAIN", sandbox.join("absent-toolchain"));
}

fn gate_in_fixture(script: &Path, sandbox: &Path) -> Command {
    let mut command = Command::new("bash");
    command.arg(script);
    isolate_gate_fixture(&mut command, sandbox);
    command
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

    let managed_run = generate_unique_run_id("hsp347-test");
    let external_run = generate_unique_run_id("hsp347-ext");
    // Managed temporary manifest is written and removed on Drop.
    let managed_path = {
        let mut lab = ManifestOnlyLab(Lab::with_ownership(
            "hsp347-test",
            managed_run.clone(),
            None,
        ));
        assert_eq!(
            lab.run_id_label_arg(),
            format!("hodei.run_id={managed_run}")
        );
        assert!(lab.parent_run_id.is_none());
        assert_eq!(lab.parent_run_id_label_arg(), None);
        lab.record_container_id(cid_zero.to_string());
        lab.record_container_id(cid_alpha.to_string());
        let manifest_text =
            fs::read_to_string(&lab.manifest_path).expect("managed manifest is readable");
        assert!(manifest_text.contains(&format!("run_id={managed_run}\n")));
        assert!(
            !manifest_text.contains("parent_run_id="),
            "a root lab must not declare a parent_run_id line:\n{manifest_text}"
        );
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

    // Caller-provided manifest base is derived into an exclusive per-instance
    // path (same parent directory, run_id embedded) and preserved on Drop.
    let external_dir = tempfile::tempdir().expect("temp dir");
    let external_base = external_dir.path().join("external-manifest.txt");
    let derived = {
        let mut lab = ManifestOnlyLab(Lab::with_ownership(
            "hsp347-ext",
            external_run.clone(),
            Some(external_base.clone()),
        ));
        lab.record_container_id(cid_zero.to_string());
        assert_eq!(
            lab.manifest_path,
            external_dir
                .path()
                .join(format!("external-manifest.{external_run}.txt")),
            "explicit manifest base must be derived per instance"
        );
        lab.manifest_path.clone()
    };
    assert!(
        !external_base.exists(),
        "the shared base path must never be written by the lab"
    );
    let ext_text =
        fs::read_to_string(&derived).expect("derived external manifest remains after Drop");
    assert!(ext_text.contains(&format!("run_id={external_run}\n")));
    assert!(ext_text.contains(&format!("container_id={cid_zero}\n")));
}

#[test]
fn concurrent_labs_under_one_root_get_exclusive_manifests_and_parent_identity() {
    let cid_a = "000000000000000000000000000000000000000000000000000000000000b001";
    let cid_b = "000000000000000000000000000000000000000000000000000000000000b002";
    let root = "root-execution-1";

    // Two concurrent instances, identical shared manifest base: the derived
    // paths MUST differ and each file must carry only its own ownership.
    let shared_dir = tempfile::tempdir().expect("temp dir");
    let shared_base = shared_dir.path().join("shared.manifest");
    let run_a = generate_unique_run_id("hsp354-a");
    let run_b = generate_unique_run_id("hsp354-b");
    let mut lab_a = ManifestOnlyLab(Lab::with_identity(
        "hsp354-a",
        run_a.clone(),
        Some(root.to_string()),
        Some(shared_base.clone()),
    ));
    let mut lab_b = ManifestOnlyLab(Lab::with_identity(
        "hsp354-b",
        run_b.clone(),
        Some(root.to_string()),
        Some(shared_base.clone()),
    ));
    assert_eq!(lab_a.parent_run_id.as_deref(), Some(root));
    assert_eq!(lab_b.parent_run_id.as_deref(), Some(root));
    assert_eq!(
        lab_a.parent_run_id_label_arg(),
        Some("hodei.parent_run_id=root-execution-1".to_string())
    );
    assert_ne!(lab_a.manifest_path, lab_b.manifest_path);
    assert_ne!(lab_a.manifest_path, shared_base);
    assert_ne!(lab_b.manifest_path, shared_base);
    assert_eq!(
        lab_a.manifest_path,
        shared_dir.path().join(format!("shared.{run_a}.manifest"))
    );
    assert_eq!(
        lab_b.manifest_path,
        shared_dir.path().join(format!("shared.{run_b}.manifest"))
    );

    lab_a.record_container_id(cid_a.to_string());
    lab_b.record_container_id(cid_b.to_string());
    let text_a = fs::read_to_string(&lab_a.manifest_path).expect("manifest a readable");
    let text_b = fs::read_to_string(&lab_b.manifest_path).expect("manifest b readable");
    assert!(text_a.contains(&format!("run_id={run_a}\n")));
    assert!(text_a.contains("parent_run_id=root-execution-1\n"));
    assert!(text_a.contains(&format!("container_id={cid_a}\n")));
    assert!(
        !text_a.contains(&run_b),
        "no cross-lab identity leak: {text_a}"
    );
    assert!(!text_a.contains(&format!("container_id={cid_b}\n")));
    assert!(text_b.contains(&format!("run_id={run_b}\n")));
    assert!(text_b.contains("parent_run_id=root-execution-1\n"));
    assert!(text_b.contains(&format!("container_id={cid_b}\n")));
    assert!(!text_b.contains(&format!("container_id={cid_a}\n")));
    // The atomic writer leaves no temporary files behind.
    for entry in fs::read_dir(shared_dir.path()).expect("dir readable") {
        let name = entry.expect("entry readable").file_name();
        assert!(
            !name.to_string_lossy().ends_with(".tmp"),
            "no temp manifest leftovers, found {name:?}"
        );
    }
    lab_a.containers.clear();
    lab_b.containers.clear();
    assert!(!shared_base.exists(), "the shared base is never written");

    // A child-only clean contract: `--run-id <CHILD>` acts exclusively on one
    // instance, so the manifest is addressable by its own run_id too.
    assert!(is_valid_run_id("hodei-lab-a-1"));

    // Exclusive path resolution for identical environments.
    let secret = Path::new("/secret").join("unused");
    let manifests_root = tempfile::tempdir().expect("temp dir");
    let dir_for = |run_id: &str| {
        resolve_lab_manifest_path(
            run_id,
            manifests_root.path().to_str(),
            manifests_root.path().to_str(),
            &secret,
        )
    };
    assert_eq!(
        dir_for("hodei-lab-a-1"),
        manifests_root.path().join("hodei-lab-a-1.manifest")
    );
    assert_ne!(dir_for("hodei-lab-a-1"), dir_for("hodei-lab-b-1"));
    // Directory-valued HODEI_LAB_MANIFEST_PATH behaves like the dir env.
    assert_eq!(
        resolve_lab_manifest_path(
            "hodei-lab-b-1",
            None,
            manifests_root.path().to_str(),
            &secret
        ),
        manifests_root.path().join("hodei-lab-b-1.manifest")
    );
    // No env at all falls back to the instance-private secret_dir.
    assert_eq!(
        resolve_lab_manifest_path("hodei-lab-a-1", None, None, &secret),
        secret.join("lab-manifest.txt")
    );
    // Explicit-file derivation is exclusive per run and reversible to the base stem.
    let base = Path::new("/evidence/lab-manifest.txt");
    assert_eq!(
        derive_exclusive_manifest_path(base, "hodei-lab-a-1"),
        Path::new("/evidence/lab-manifest.hodei-lab-a-1.txt")
    );
    assert_ne!(
        derive_exclusive_manifest_path(base, "hodei-lab-a-1"),
        derive_exclusive_manifest_path(base, "hodei-lab-b-1")
    );
    assert_eq!(
        derive_exclusive_manifest_path(Path::new("/evidence/manifest"), "child"),
        Path::new("/evidence/manifest.child")
    );

    // Child identities are always unique and valid, even for the same prefix.
    let child_a = generate_unique_run_id("hsp354");
    let child_b = generate_unique_run_id("hsp354");
    assert!(is_valid_run_id(&child_a) && is_valid_run_id(&child_b));
    assert_ne!(child_a, child_b);
    assert!(child_a.starts_with("hodei-lab-hsp354-"));
}

#[test]
fn a_lab_cannot_be_its_own_parent() {
    let result = std::panic::catch_unwind(|| {
        Lab::with_identity(
            "hsp354-self",
            "same-id".to_string(),
            Some("same-id".to_string()),
            None,
        );
    });
    assert!(result.is_err(), "run_id == parent_run_id must be rejected");
}

#[test]
fn dgraph_gate_fixture_isolates_inherited_roots_and_preserves_foreign_evidence() {
    let script = root().join("scripts/dgraph-it-gate.sh");
    for mode in ["absolute", "relative", "standalone"] {
        let owner = tempfile::tempdir().expect("fixture owner");
        let sandbox = owner.path().join("child");
        fs::create_dir(&sandbox).unwrap();
        let foreign = if mode == "relative" {
            sandbox.join("parent-uat")
        } else {
            owner.path().join("parent-uat")
        };
        fs::create_dir_all(foreign.join("manifests")).unwrap();
        let status_sentinel = foreign.join("dgraph-it-status.txt");
        let manifest_sentinel = foreign.join("manifests/foreign.manifest");
        fs::write(&status_sentinel, "foreign pipeline evidence").unwrap();
        fs::write(&manifest_sentinel, "foreign ownership identity").unwrap();
        let inherited_root = if mode == "relative" {
            PathBuf::from("parent-uat")
        } else {
            foreign.clone()
        };
        let mut command = Command::new("bash");
        command
            .arg(&script)
            .env("HODEI_UAT_ROOT", inherited_root)
            .env("HODEI_UAT_RUN_ID", "parent-uat-run")
            .env("HODEI_LAB_RUN_ID", "parent-lab-run")
            .env("HODEI_LAB_MANIFEST_DIR", foreign.join("manifests"))
            .env("HODEI_LAB_MANIFEST_PATH", &manifest_sentinel)
            .env("HODEI_GRAPH_IT_ENDPOINT", "parent.invalid:9080")
            .env("TMPDIR", &foreign);
        isolate_gate_fixture(&mut command, &sandbox);
        if mode == "standalone" {
            // Exercise the historical fallback in this private child only;
            // never change the pipeline process's exported environment.
            command.env_remove("HODEI_UAT_ROOT");
        }
        let output = command.output().expect("fixture gate");
        assert!(
            output.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let status = fs::read_to_string(sandbox.join("target/uat/dgraph-it-status.txt")).unwrap();
        assert!(
            status.starts_with("NOT_RUN:"),
            "parent endpoint leaked: {status}"
        );
        assert!(status.contains("HODEI_UAT_RUN_ID=fixture-uat\n"));
        assert!(!status.contains("parent-lab-run") && !status.contains("parent-uat-run"));
        assert!(
            !status.contains(&foreign.display().to_string()),
            "parent ownership leaked: {status}"
        );
        assert!(
            status.contains(
                &sandbox
                    .join("tmp/hodei-lab-manifests")
                    .display()
                    .to_string()
            )
        );
        assert_eq!(
            fs::read_to_string(&status_sentinel).unwrap(),
            "foreign pipeline evidence"
        );
        assert_eq!(
            fs::read_to_string(&manifest_sentinel).unwrap(),
            "foreign ownership identity"
        );
        assert_eq!(fs::read_dir(&foreign).unwrap().count(), 2);
        assert_eq!(fs::read_dir(foreign.join("manifests")).unwrap().count(), 1);
    }
}

#[test]
fn dgraph_it_gate_records_run_id_and_manifest_while_preserving_status_contract() {
    let script = root().join("scripts/dgraph-it-gate.sh");

    // NOT_RUN case: HODEI_GRAPH_IT_ENDPOINT unset
    let dir_not_run = tempfile::tempdir().expect("temp dir");
    let out_not_run = gate_in_fixture(&script, dir_not_run.path())
        .env_remove("HODEI_GRAPH_IT_ENDPOINT")
        .env("HODEI_LAB_RUN_ID", "run-a")
        .env(
            "HODEI_LAB_MANIFEST_PATH",
            dir_not_run.path().join("run-a.manifest"),
        )
        .output()
        .expect("dgraph-it-gate runs");
    assert!(out_not_run.status.success());
    let status_not_run =
        fs::read_to_string(dir_not_run.path().join("target/uat/dgraph-it-status.txt"))
            .expect("status file written");
    assert!(status_not_run.starts_with("NOT_RUN: HODEI_GRAPH_IT_ENDPOINT is not set."));
    assert!(status_not_run.contains("HODEI_LAB_RUN_ID=run-a\n"));
    assert!(status_not_run.contains(&format!(
        "HODEI_LAB_MANIFEST_PATH={}\n",
        dir_not_run.path().join("run-a.manifest").display()
    )));

    // RUN case: HODEI_GRAPH_IT_ENDPOINT set
    let dir_run = tempfile::tempdir().expect("temp dir");
    let out_run = gate_in_fixture(&script, dir_run.path())
        .env("HODEI_GRAPH_IT_ENDPOINT", "127.0.0.1:9080")
        .env("HODEI_LAB_RUN_ID", "run-ab")
        .env(
            "HODEI_LAB_MANIFEST_PATH",
            dir_run.path().join("run-ab.manifest"),
        )
        .output()
        .expect("dgraph-it-gate runs");
    assert!(out_run.status.success());
    let status_run = fs::read_to_string(dir_run.path().join("target/uat/dgraph-it-status.txt"))
        .expect("status file written");
    assert!(status_run.starts_with("RUN: the *_it targets run against 127.0.0.1:9080"));
    assert!(!status_run.contains("NOT_RUN:"));
    assert!(status_run.contains("HODEI_LAB_RUN_ID=run-ab\n"));
    assert!(status_run.contains(&format!(
        "HODEI_LAB_MANIFEST_PATH={}\n",
        dir_run.path().join("run-ab.manifest").display()
    )));

    // With a provided root identity but no manifest dir, the gate creates and
    // exports an exclusive per-root manifest directory outside target/uat.
    let dir_dir = tempfile::tempdir().expect("temp dir");
    let out_dir = gate_in_fixture(&script, dir_dir.path())
        .env_remove("HODEI_GRAPH_IT_ENDPOINT")
        .env("HODEI_LAB_RUN_ID", "run-dir")
        .env_remove("HODEI_LAB_MANIFEST_DIR")
        .env_remove("HODEI_LAB_MANIFEST_PATH")
        .output()
        .expect("dgraph-it-gate runs");
    assert!(out_dir.status.success());
    let status_dir = fs::read_to_string(dir_dir.path().join("target/uat/dgraph-it-status.txt"))
        .expect("status file written");
    let tmp_root = dir_dir.path().join("tmp");
    let expected_dir = tmp_root.join("hodei-lab-manifests").join("run-dir");
    assert!(
        status_dir.contains(&format!(
            "HODEI_LAB_MANIFEST_DIR={}",
            expected_dir.display()
        )),
        "status must record the exclusive manifest dir: {status_dir}"
    );
    assert!(
        expected_dir.is_dir(),
        "the gate must create the manifest directory"
    );

    // Without any identity the gate GENERATES a unique validated root id and
    // its own manifest directory; two runs never share an identity.
    let generated: Vec<String> = (0..2)
        .map(|_| {
            let dir_gen = tempfile::tempdir().expect("temp dir");
            let out_gen = gate_in_fixture(&script, dir_gen.path())
                .env_remove("HODEI_GRAPH_IT_ENDPOINT")
                .env_remove("HODEI_LAB_RUN_ID")
                .env_remove("HODEI_LAB_MANIFEST_DIR")
                .env_remove("HODEI_LAB_MANIFEST_PATH")
                .output()
                .expect("dgraph-it-gate runs");
            assert!(out_gen.status.success());
            let status_gen =
                fs::read_to_string(dir_gen.path().join("target/uat/dgraph-it-status.txt"))
                    .expect("status file written");
            let run_line = status_gen
                .lines()
                .find(|line| line.starts_with("HODEI_LAB_RUN_ID="))
                .expect("gate records the generated run id")
                .to_string();
            let run_id = run_line.strip_prefix("HODEI_LAB_RUN_ID=").expect("prefix");
            assert!(run_id.starts_with("hodei-gate-"), "generated id: {run_id}");
            assert!(
                is_valid_run_id(run_id),
                "generated id must be valid: {run_id}"
            );
            let dir_line = status_gen
                .lines()
                .find(|line| line.starts_with("HODEI_LAB_MANIFEST_DIR="))
                .expect("gate records the manifest dir")
                .to_string();
            let manifest_dir = PathBuf::from(
                dir_line
                    .strip_prefix("HODEI_LAB_MANIFEST_DIR=")
                    .expect("prefix"),
            );
            assert_eq!(
                manifest_dir.parent().map(Path::to_path_buf),
                Some(dir_gen.path().join("tmp").join("hodei-lab-manifests")),
                "manifest dir must live under the ephemeral manifests root"
            );
            assert!(
                manifest_dir.is_dir(),
                "gate must create the manifest dir: {}",
                manifest_dir.display()
            );
            assert!(
                !dir_gen
                    .path()
                    .join("target/uat")
                    .join("hodei-lab-manifests")
                    .exists(),
                "manifests must never pollute target/uat"
            );
            format!("{run_line}\n{dir_line}")
        })
        .collect();
    assert_ne!(
        generated[0], generated[1],
        "generated identities must differ"
    );

    // Invalid HODEI_LAB_RUN_ID fails closed (exit 2)
    let dir_bad = tempfile::tempdir().expect("temp dir");
    let out_bad = gate_in_fixture(&script, dir_bad.path())
        .env("HODEI_GRAPH_IT_ENDPOINT", "127.0.0.1:9080")
        .env("HODEI_LAB_RUN_ID", "bad run id")
        .output()
        .expect("dgraph-it-gate runs");
    assert_eq!(out_bad.status.code(), Some(2));
}
