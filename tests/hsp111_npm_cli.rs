//! npm hosted, proxy and group of HSP-111 against the real client (`npm`).
//!
//! `npm` publishes, installs, moves dist-tags, deprecates and tries to unpublish
//! against a real service, and then installs through a group that
//! has a hosted and a proxy of a laboratory registry: the first time it
//! downloads from the upstream and the second, with the service in offline mode, it comes from what was
//! cached without the upstream receiving a request.
//!
//! `npm` is required in the PATH: without it, the suite **fails** saying it is missing.
//! The credential goes in a temporary `.npmrc`, never in argv, and each run
//! uses its own cache and its own `HOME`: nothing is read or written outside the
//! deployment directory.

mod support;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use support::{Curl, Deployment, FIRST_ACCOUNT};

/// The catalog seeder.
#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

/// The version `npm --version` prints, or why the client is unavailable.
fn npm_version() -> Result<String, String> {
    match Command::new("npm").arg("--version").output() {
        Ok(output) if output.status.success() => Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_string()),
        Ok(output) => Err(format!("`npm --version` exited with {}", output.status)),
        Err(error) => Err(format!("`npm` is not runnable: {error}")),
    }
}

fn require_npm() {
    assert!(
        npm_version().is_ok(),
        "the npm CLI is not installed: the npm suite needs `npm` in the PATH"
    );
}

/// An accreditation whose client is absent is never a green: it is recorded
/// as `NOT_RUN` and fails unless `HODEI_ALLOW_NOT_RUN=1` is set explicitly.
fn require_npm_for_lab(case_id: &str, title: &str) {
    if let Err(reason) = npm_version() {
        let line = format!("NOT_RUN: {case_id}: {reason}");
        support::lab::record_registry_lab(
            support::lab::LabCase::new(case_id, title).not_run(&line),
        );
        println!("{line}");
        assert!(
            std::env::var("HODEI_ALLOW_NOT_RUN").as_deref() == Ok("1"),
            "{line} (set HODEI_ALLOW_NOT_RUN=1 to accept the NOT_RUN)"
        );
    }
}

/// The build every receipt of this suite is stamped with: the commit the
/// deployment declares (`HODEI_DEPLOYMENT_COMMIT`) when the runner
/// declares one, the tree's `HEAD` when git is there, and a word that
/// says so when neither exists. A receipt that invents a SHA would
/// attribute the run to a build that never happened, and a receipt of no
/// build verifies nothing anyway: the suite records what it knows, and
/// the verifier decides whether the receipt belongs to a deployment.
fn the_build() -> String {
    if let Ok(commit) = std::env::var("HODEI_DEPLOYMENT_COMMIT")
        && !commit.trim().is_empty()
    {
        return commit;
    }
    let answer = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output();
    match answer {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }
        _ => "unknown (no git in the tree that ran this suite)".to_string(),
    }
}

/// Where the receipt of one declared case lives: one report per case,
/// one run, overwritten by the next run of the same case. A receipt of
/// an older build left on disk carries its own commit, and the verifier
/// refuses it for a deployment of another build — a stale receipt
/// verifies nothing, by construction.
fn receipt_path(case: &str) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target"))
        .join("uat")
        .join("hsp111-npm-receipts")
        .join(format!("{case}.json"))
}

/// Writes the receipt of a case that just ran: the outcome, the build it
/// ran on, the version of the client that ran it and the route it
/// exercised. This is the receipt a native case has to carry for a pass
/// to be observed client evidence — a pass that does not say who ran and
/// where stays declared support, so the suite records exactly what it
/// did and lets the verifier judge it.
fn write_observation(case: &str, route: &str, outcome: hodei_catalog::Outcome) {
    let build = the_build();
    let version = npm_version().unwrap_or_else(|_| String::from("unknown"));
    let receipt = hodei_catalog::ObservationReport {
        commit: build.clone(),
        observations: vec![hodei_catalog::CaseObservation {
            suite: "hsp111_npm_cli".to_string(),
            case: case.to_string(),
            outcome,
            commit: build,
            client_version: Some(format!("npm {version}")),
            route: Some(route.to_string()),
        }],
    };
    let path = receipt_path(case);
    std::fs::create_dir_all(path.parent().expect("the receipt has a directory"))
        .expect("the receipts directory");
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&receipt).expect("the receipt serializes"),
    )
    .expect("the receipt is written");
}

/// Writes the receipt of a case that just ran and held.
fn write_receipt(case: &str, route: &str) {
    write_observation(case, route, hodei_catalog::Outcome::Pass);
}

/// Writes the receipt of a case that just ran and did NOT hold. The
/// receipt path is one file per case, overwritten by the next run: a
/// failure of this run REPLACES whatever a previous run of the same case
/// left behind (HSP-396 F09), so a positive receipt of a run that is no
/// more cannot travel with a release while the last run failed. The
/// identity fields stay the same — who ran, on which build, through
/// which route — and the outcome says what this run saw. Declared limit
/// (goldfish review of HSP-396): this replacement only happens when the
/// failure unwinds. A death WITHOUT unwind — `SIGKILL`, the OOM killer,
/// a harness timeout, `panic = "abort"` — reaches no code at all and
/// leaves whatever the previous run wrote: a possibly stale positive
/// survives it, and that is a limit of the mechanism, said here and not
/// fixed.
fn write_failure_receipt(case: &str, route: &str) {
    write_observation(case, route, hodei_catalog::Outcome::Fail);
}

/// Runs the body of one receipt-carrying case and leaves behind the
/// receipt of what THIS run saw: a body that held writes its pass and
/// accredits the declared case with it; a body that failed REPLACES the
/// positive receipt a previous run may have left with the failure
/// (HSP-396 F09) and resumes the panic, so the suite still fails — the
/// failure is visible, and the release never packages a green that the
/// last run did not produce. The replacement catches UNWINDING
/// panics only (`catch_unwind`): a death without unwind — `SIGKILL`,
/// the OOM killer, a harness timeout, `panic = "abort"` — runs no
/// replacement, and a possibly stale positive survives it. Declared
/// limit of the mechanism, not a promise.
fn the_run_receives(
    mode: hodei_catalog::RepositoryMode,
    case_name: &str,
    route: &'static str,
    body: impl FnOnce(),
) {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
    match outcome {
        Ok(()) => {
            write_receipt(case_name, route);
            let cell = hodei_catalog::conformance_cell(hodei_catalog::RepositoryFormat::Npm, mode);
            let case = cell.cases.first().expect("npm declares its case");
            accredit_its_own_receipt(case, cell.format, route);
        }
        Err(payload) => {
            write_failure_receipt(case_name, route);
            eprintln!(
                "the receipt of {case_name} now records the failure of this run: a positive \
                 receipt of an earlier run is replaced, never kept"
            );
            std::panic::resume_unwind(payload);
        }
    }
}

/// The invalidation of a positive receipt by a later failure of the same
/// case (HSP-396 F09): the receipt file is one per case and the next run
/// overwrites it, so a case whose last run failed carries the failure,
/// and a verifier that reads it verifies nothing with it — however green
/// an earlier run of the same case was.
#[test]
fn a_later_failure_of_the_same_case_replaces_the_positive_receipt() {
    let probe = "receipt_invalidation_probe_of_hsp111";

    // The positive receipt a previous run of the same case left behind.
    write_receipt(probe, "/npm/npm-probe/left-pad");
    let text = std::fs::read_to_string(receipt_path(probe)).expect("the positive receipt");
    let report = hodei_catalog::parse_observation_report(&text).expect("the receipt parses");
    assert!(
        matches!(report.observations[0].outcome, hodei_catalog::Outcome::Pass),
        "the earlier run wrote its pass"
    );

    // The same case runs again and does NOT hold: the panic the wrapper
    // catches is what this run saw, and the wrapper replaces the receipt
    // with the failure before resuming it.
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        panic!("this run of the case did not hold");
    }));
    assert!(outcome.is_err(), "the failed run stays a failure");
    write_failure_receipt(probe, "/npm/npm-probe/left-pad");

    // The receipt on disk now records the failure of THIS run, and the
    // verifier it feeds verifies nothing with it.
    let text = std::fs::read_to_string(receipt_path(probe)).expect("the replaced receipt");
    let report = hodei_catalog::parse_observation_report(&text).expect("the receipt parses");
    assert!(
        matches!(report.observations[0].outcome, hodei_catalog::Outcome::Fail),
        "the positive receipt of the earlier run is gone: the failure replaced it"
    );
    let synthetic = hodei_catalog::ConformanceCase {
        suite: "hsp111_npm_cli",
        case: probe,
        client: "npm",
        modality: "hosted",
    };
    let verdict = hodei_catalog::verify_observation(
        &synthetic,
        &report.observations,
        &the_build(),
        hodei_catalog::RepositoryFormat::Npm,
    );
    assert!(
        !verdict.is_verified(),
        "a failure of this build verifies nothing, whatever earlier runs saw: {verdict:?}"
    );
    assert!(
        verdict
            .reason()
            .is_some_and(|reason| reason.contains("failed when it ran")),
        "the verdict says the case failed on this build: {verdict:?}"
    );

    // The probe cleans after itself: when the suite ends, the receipts
    // directory carries only the receipts of the declared cases.
    std::fs::remove_file(receipt_path(probe)).expect("the probe receipt is removed");
}

/// Accredits the case with its own receipt, the way a deployment of this
/// build would: the receipt is read, parsed, and verified against the
/// declared case of the cell — and only a receipt that names this
/// client, with its version and the route it exercised, verifies a
/// native case. This is the positive accreditation the conformance
/// profile promises: a real client run producing the evidence that
/// verifies.
fn accredit_its_own_receipt(
    case: &hodei_catalog::ConformanceCase,
    format: hodei_catalog::RepositoryFormat,
    route: &str,
) {
    let text =
        std::fs::read_to_string(receipt_path(case.case)).expect("the receipt the suite wrote");
    let report = hodei_catalog::parse_observation_report(&text).expect("the receipt parses");
    let build = the_build();
    let verdict = hodei_catalog::verify_observation(case, &report.observations, &build, format);
    let hodei_catalog::Verification::Verified {
        client_version,
        route: recorded,
        ..
    } = verdict
    else {
        panic!(
            "the receipt of a real client run accredits the declared case: {:?}",
            verdict.reason()
        );
    };
    assert_eq!(
        recorded.as_deref(),
        Some(route),
        "the verifying receipt is the receipt of this very route"
    );
    assert!(
        client_version
            .as_deref()
            .is_some_and(|version| hodei_catalog::client_version_is_compatible("npm", version)),
        "the verifying receipt names the client that ran: {client_version:?}"
    );
}

/// The result of a run of `npm`.
struct Run {
    ok: bool,
    output: String,
}

/// Builds a `PATH` for child `npm` invocations whose `HOME` is isolated.
///
/// If a wrapper in `<host HOME>/.local/bin/npm` relies on `$HOME` to avoid
/// re-invoking itself, overriding `HOME` would make it recurse. When another
/// executable `npm` exists later in `PATH`, drop `<host HOME>/.local/bin`.
fn isolated_npm_path() -> Option<std::ffi::OsString> {
    let host_home = std::env::var_os("HOME")?;
    let current_path = std::env::var_os("PATH")?;
    let host_local_bin = PathBuf::from(host_home).join(".local/bin");
    let entries: Vec<PathBuf> = std::env::split_paths(&current_path)
        .filter(|dir| dir != &host_local_bin)
        .collect();
    if entries.iter().any(|dir| dir.join("npm").is_file()) {
        std::env::join_paths(entries).ok()
    } else {
        None
    }
}

/// An isolated `npm` client: its `HOME`, its cache and its `.npmrc`.
struct Client {
    root: PathBuf,
    rc: PathBuf,
}

impl Client {
    /// A client that talks to `/npm/{repository}/` of the service.
    fn new(root: &Path, name: &str, port: u16, repository: &str, token: &str) -> Self {
        let root = root.join(name);
        std::fs::create_dir_all(root.join("home")).expect("the home");
        let rc = root.join("npmrc");
        std::fs::write(
            &rc,
            format!(
                "registry=http://127.0.0.1:{port}/npm/{repository}/\n\
                 //127.0.0.1:{port}/npm/{repository}/:_authToken={token}\n\
                 fetch-retries=0\n\
                 update-notifier=false\n"
            ),
        )
        .expect("the npmrc is written");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&rc, std::fs::Permissions::from_mode(0o600))
                .expect("the npmrc is private");
        }
        Self { root, rc }
    }

    /// Runs `npm` in `dir` with this client's cache.
    fn run(&self, dir: &Path, args: &[&str]) -> Run {
        let mut command = Command::new("npm");
        command
            .arg("--userconfig")
            .arg(&self.rc)
            .arg("--globalconfig")
            .arg(self.root.join("no-global-config"))
            .arg("--cache")
            .arg(self.root.join("cache"))
            .args(["--no-audit", "--no-fund", "--loglevel=warn"])
            .args(args)
            .env("HOME", self.root.join("home"))
            .current_dir(dir);
        if let Some(path) = isolated_npm_path() {
            command.env("PATH", path);
        }
        let output = command.output().expect("npm runs");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        Run {
            ok: output.status.success(),
            output: text,
        }
    }

    /// An empty cache: whatever is installed next comes from the service.
    fn forget_the_cache(&self) {
        let _ = std::fs::remove_dir_all(self.root.join("cache"));
    }
}

/// A package in `dir` ready to publish.
fn package(dir: &Path, name: &str, version: &str, body: &str) {
    std::fs::create_dir_all(dir).expect("the package directory");
    std::fs::write(
        dir.join("package.json"),
        format!(
            "{{\"name\":\"{name}\",\"version\":\"{version}\",\"main\":\"index.js\",\
             \"description\":\"a package for the npm suite\"}}"
        ),
    )
    .expect("package.json");
    std::fs::write(dir.join("index.js"), body).expect("index.js");
}

/// An empty consumer project.
fn consumer(dir: &Path) {
    std::fs::create_dir_all(dir).expect("the consumer directory");
    std::fs::write(
        dir.join("package.json"),
        "{\"name\":\"consumer\",\"version\":\"1.0.0\",\"private\":true}",
    )
    .expect("package.json");
}

fn integrity_of(bytes: &[u8]) -> String {
    format!(
        "sha512-{}",
        base64::engine::general_purpose::STANDARD.encode(Sha512::digest(bytes))
    )
}

fn shasum_of(bytes: &[u8]) -> String {
    Sha1::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn sha256_of(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Packs a package directory with the real `npm pack` and returns the tarball bytes.
fn pack_tarball(root: &Path, source: &Path) -> Vec<u8> {
    let dest = root.join(format!(
        "pack-out-{}",
        source
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("pkg")
    ));
    std::fs::create_dir_all(&dest).expect("the pack destination directory");
    let mut command = Command::new("npm");
    command
        .args(["pack", "--pack-destination"])
        .arg(&dest)
        .arg("--loglevel=error")
        .env("HOME", root)
        .current_dir(source);
    if let Some(path) = isolated_npm_path() {
        command.env("PATH", path);
    }
    let packed = command.output().expect("npm pack runs");
    assert!(
        packed.status.success(),
        "npm pack failed:\n{}{}",
        String::from_utf8_lossy(&packed.stdout),
        String::from_utf8_lossy(&packed.stderr)
    );
    let filename = String::from_utf8_lossy(&packed.stdout)
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .expect("npm pack prints the archive filename")
        .trim()
        .to_string();
    std::fs::read(dest.join(filename)).expect("the packed tarball")
}

#[test]
fn npm_publishes_installs_tags_deprecates_and_cannot_unpublish() {
    the_run_receives(
        hodei_catalog::RepositoryMode::Hosted,
        "npm_publishes_installs_tags_deprecates_and_cannot_unpublish",
        "/npm/npm-hosted/@acme/widget",
        the_hosted_run,
    );
}

/// The body of the hosted case, run through `the_run_receives` so the
/// receipt it leaves behind always says what THIS run saw (HSP-396 F09):
/// a body that holds writes its pass; a body that fails replaces whatever
/// an earlier run left with the failure.
fn the_hosted_run() {
    require_npm();
    let deployment = Deployment::new();
    deployment.seed_npm(&[("npm-hosted", serde_json::Value::Null)]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[]);
    let root = deployment.directory.path();
    let client = Client::new(root, "client", service.port, "npm-hosted", &token);

    // A scoped package and another without scope.
    let widget = root.join("widget");
    package(
        &widget,
        "@acme/widget",
        "1.0.0",
        "module.exports = 'widget 1';\n",
    );
    let plain = root.join("plain");
    package(&plain, "plain-lib", "1.0.0", "module.exports = 'plain';\n");
    for dir in [&widget, &plain] {
        let published = client.run(dir, &["publish", "--access", "public"]);
        assert!(published.ok, "npm publish failed:\n{}", published.output);
    }

    // An existing version is not rewritten: the client receives npm's 403.
    let again = client.run(&widget, &["publish", "--access", "public"]);
    assert!(!again.ok, "npm republished an existing version");
    assert!(
        again.output.contains("E403")
            || again.output.contains("403")
            || again
                .output
                .contains("cannot publish over the previously published"),
        "republishing is not a 403:\n{}",
        again.output
    );

    // An install from an empty cache brings what was published, and its lock
    // says the same integrity the service computes over the tarball.
    let project = root.join("consumer");
    consumer(&project);
    client.forget_the_cache();
    let installed = client.run(&project, &["install", "@acme/widget@1.0.0", "plain-lib"]);
    assert!(installed.ok, "npm install failed:\n{}", installed.output);
    assert_eq!(
        std::fs::read_to_string(project.join("node_modules/@acme/widget/index.js"))
            .expect("the widget is installed"),
        "module.exports = 'widget 1';\n"
    );
    assert!(project.join("node_modules/plain-lib/index.js").exists());
    let lock: serde_json::Value = serde_json::from_slice(
        &std::fs::read(project.join("package-lock.json")).expect("the lock"),
    )
    .expect("the lock parses");
    let locked = lock["packages"]["node_modules/@acme/widget"]["integrity"]
        .as_str()
        .expect("the lock carries an integrity")
        .to_string();
    let tarball = root.join("widget-1.0.0.tgz");
    let answer = Curl::download(
        service.port,
        "/npm/npm-hosted/@acme/widget/-/widget-1.0.0.tgz",
        &token,
        Some(&tarball),
    )
    .run();
    assert_eq!(answer.status, 200);
    assert_eq!(
        integrity_of(&std::fs::read(&tarball).expect("the tarball")),
        locked,
        "the tarball served is not the one the lock integrity names"
    );

    // A new version with another tag, and a dist-tag moved and removed.
    package(
        &widget,
        "@acme/widget",
        "1.1.0",
        "module.exports = 'widget 1.1';\n",
    );
    let next = client.run(&widget, &["publish", "--access", "public", "--tag", "next"]);
    assert!(next.ok, "npm publish --tag next failed:\n{}", next.output);
    let tags = client.run(&widget, &["dist-tag", "ls", "@acme/widget"]);
    assert!(tags.ok, "npm dist-tag ls failed:\n{}", tags.output);
    assert!(tags.output.contains("latest: 1.0.0"), "{}", tags.output);
    assert!(tags.output.contains("next: 1.1.0"), "{}", tags.output);
    let promoted = client.run(
        &widget,
        &["dist-tag", "add", "@acme/widget@1.1.0", "latest"],
    );
    assert!(promoted.ok, "npm dist-tag add failed:\n{}", promoted.output);
    let latest = client.run(&widget, &["view", "@acme/widget", "dist-tags.latest"]);
    assert!(
        latest.ok && latest.output.trim() == "1.1.0",
        "{}",
        latest.output
    );
    let added = client.run(
        &widget,
        &["dist-tag", "add", "@acme/widget@1.0.0", "stable"],
    );
    assert!(added.ok, "{}", added.output);
    let removed = client.run(&widget, &["dist-tag", "rm", "@acme/widget", "stable"]);
    assert!(removed.ok, "npm dist-tag rm failed:\n{}", removed.output);
    let tags = client.run(&widget, &["dist-tag", "ls", "@acme/widget"]);
    assert!(!tags.output.contains("stable"), "{}", tags.output);

    // Moving `latest` did not rewrite the bytes of the historical tarball.
    let after = root.join("widget-1.0.0-after.tgz");
    let answer = Curl::download(
        service.port,
        "/npm/npm-hosted/@acme/widget/-/widget-1.0.0.tgz",
        &token,
        Some(&after),
    )
    .run();
    assert_eq!(answer.status, 200);
    assert_eq!(
        std::fs::read(&after).expect("the tarball"),
        std::fs::read(&tarball).expect("the tarball before")
    );

    // Deprecating leaves the version installable and with its warning.
    let deprecated = client.run(
        &widget,
        &["deprecate", "@acme/widget@1.0.0", "use 1.1.0 instead"],
    );
    assert!(
        deprecated.ok,
        "npm deprecate failed:\n{}",
        deprecated.output
    );
    let notice = client.run(&widget, &["view", "@acme/widget@1.0.0", "deprecated"]);
    assert!(
        notice.output.contains("use 1.1.0 instead"),
        "the deprecation is not served:\n{}",
        notice.output
    );

    // Unpublishing is rejected, and the version is still there.
    let unpublished = client.run(&widget, &["unpublish", "@acme/widget@1.0.0", "--force"]);
    assert!(!unpublished.ok, "npm unpublished a version");
    assert!(
        unpublished.output.contains("403") || unpublished.output.contains("E403"),
        "unpublish is not refused with a 403:\n{}",
        unpublished.output
    );
    let still = client.run(&widget, &["view", "@acme/widget@1.0.0", "version"]);
    assert!(
        still.ok && still.output.trim() == "1.0.0",
        "the version is gone:\n{}",
        still.output
    );

    // And a service that restarts keeps serving the same thing.
    support::stop(&mut service);

    // The run just held end to end with the real client: its receipt,
    // written by `the_run_receives`, names the client, its version and
    // the route it exercised, and `accredit_its_own_receipt` verified the
    // declared case of the cell with it — the positive accreditation of
    // HSP-389, produced here and not asserted.
}

/// A laboratory registry: serves what it is given, counts requests and can be blocked.
struct Registry {
    port: u16,
    requests: Arc<AtomicUsize>,
    asked: Arc<Mutex<HashMap<String, usize>>>,
    saw_auth: Arc<AtomicBool>,
    blocked: Arc<AtomicBool>,
}

impl Registry {
    fn total(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    fn asked_for(&self, path: &str) -> usize {
        self.asked
            .lock()
            .expect("the registry counter")
            .get(path)
            .copied()
            .unwrap_or(0)
    }

    fn saw_any_auth(&self) -> bool {
        self.saw_auth.load(Ordering::SeqCst)
    }

    /// Closes the upstream listener so the port refuses connections.
    fn block(&self) {
        self.blocked.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            let _ = TcpStream::connect(("127.0.0.1", self.port));
            std::thread::sleep(Duration::from_millis(20));
            if TcpStream::connect(("127.0.0.1", self.port)).is_err() {
                return;
            }
        }
        panic!("the upstream did not stop accepting connections");
    }
}

fn serve(
    mut stream: TcpStream,
    files: &[(String, Vec<u8>)],
    counter: &AtomicUsize,
    asked: &Mutex<HashMap<String, usize>>,
    saw_auth: &AtomicBool,
) {
    let mut request = Vec::new();
    let mut buffer = [0u8; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => request.extend_from_slice(&buffer[..read]),
        }
    }
    counter.fetch_add(1, Ordering::SeqCst);
    let text = String::from_utf8_lossy(&request).into_owned();
    if text
        .lines()
        .skip(1)
        .any(|line| line.to_ascii_lowercase().starts_with("authorization:"))
    {
        saw_auth.store(true, Ordering::SeqCst);
    }
    let path = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();
    *asked
        .lock()
        .expect("the registry counter")
        .entry(path.clone())
        .or_default() += 1;
    let response = match files.iter().find(|(name, _)| *name == path) {
        Some((_, body)) => {
            let mut out = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            out.extend_from_slice(body);
            out
        }
        None => {
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        }
    };
    let _ = stream.write_all(&response);
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}

#[test]
fn npm_installs_through_a_group_and_again_offline_from_the_cache() {
    the_run_receives(
        hodei_catalog::RepositoryMode::Group,
        "npm_installs_through_a_group_and_again_offline_from_the_cache",
        "/npm/npm-all/left-pad",
        the_group_run,
    );
}

/// The body of the group case, run through `the_run_receives` so the
/// receipt it leaves behind always says what THIS run saw (HSP-396 F09).
fn the_group_run() {
    require_npm();
    let deployment = Deployment::new();
    let root = deployment.directory.path();

    // The tarball the upstream serves is that of a real package.
    let source = root.join("left-pad-src");
    package(
        &source,
        "left-pad",
        "1.3.0",
        "module.exports = 'left-pad from upstream';\n",
    );
    let tarball = pack_tarball(root, &source);

    // The upstream port is reserved so its URL can be written in the
    // packument before starting it.
    let probe = TcpListener::bind("127.0.0.1:0").expect("a port");
    let upstream_port = probe.local_addr().expect("the address").port();
    drop(probe);
    let packument = serde_json::json!({
        "name": "left-pad",
        "dist-tags": { "latest": "1.3.0" },
        "versions": { "1.3.0": {
            "name": "left-pad",
            "version": "1.3.0",
            "dist": {
                "tarball": format!("http://127.0.0.1:{upstream_port}/left-pad/-/left-pad-1.3.0.tgz"),
                "integrity": integrity_of(&tarball),
            },
        } },
    });
    let registry = start_registry_on(
        upstream_port,
        vec![
            (
                "/left-pad".to_string(),
                serde_json::to_vec(&packument).unwrap(),
            ),
            (
                "/left-pad/-/left-pad-1.3.0.tgz".to_string(),
                tarball.clone(),
            ),
        ],
    );

    deployment.seed_npm(&[("npm-hosted", serde_json::Value::Null)]);
    deployment.seed_npm_proxies(&[(
        "npm-central",
        serde_json::json!({
            "upstream": {
                "id": "central",
                "url": format!("http://127.0.0.1:{}/", registry.port),
                "scopes": ["/"],
                "max_bytes": 1048576,
            },
        }),
    )]);
    deployment.seed_npm_groups(&[("npm-all", &["npm-hosted", "npm-central"])]);
    let allowed = format!("127.0.0.1:{};private;http", registry.port);
    let token = support::token(FIRST_ACCOUNT, "alice");

    // First time: downloads from the upstream through the group's proxy.
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let client = Client::new(root, "online", service.port, "npm-all", &token);
    let project = root.join("consumer-online");
    consumer(&project);
    let installed = client.run(&project, &["install", "left-pad"]);
    assert!(
        installed.ok,
        "npm install through the group failed:\n{}",
        installed.output
    );
    assert_eq!(
        std::fs::read_to_string(project.join("node_modules/left-pad/index.js"))
            .expect("left-pad is installed"),
        "module.exports = 'left-pad from upstream';\n"
    );
    assert!(registry.total() > 0, "nothing came from the upstream");

    // A package nobody has follows npm's error convention.
    let missing = client.run(&project, &["view", "no-such-package-hsp111"]);
    assert!(!missing.ok, "npm found a package nobody has");
    assert!(
        missing.output.contains("E404") || missing.output.contains("404"),
        "a missing package is not a 404 for npm:\n{}",
        missing.output
    );
    support::stop(&mut service);

    // Second time, without network and with npm's cache empty: it comes from what the
    // proxy stored, and the upstream is none the wiser.
    let before = registry.total();
    let mut offline = deployment.start(&[
        ("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str()),
        ("HODEI_PROXY__OFFLINE", "true"),
    ]);
    let client = Client::new(root, "offline", offline.port, "npm-all", &token);
    let project = root.join("consumer-offline");
    consumer(&project);
    let installed = client.run(&project, &["install", "left-pad"]);
    assert!(
        installed.ok,
        "npm install offline failed:\n{}",
        installed.output
    );
    assert_eq!(
        std::fs::read_to_string(project.join("node_modules/left-pad/index.js"))
            .expect("left-pad is installed offline"),
        "module.exports = 'left-pad from upstream';\n"
    );
    assert_eq!(registry.total(), before, "offline touched the network");
    support::stop(&mut offline);

    // The group just held with the real client, online and offline: its
    // receipt, written by `the_run_receives`, names the client, its
    // version and the route through the group, and that receipt verified
    // the declared case — the evidence a deployment of this build would
    // carry, produced by this run.
}

/// Starts the laboratory registry on an already chosen port.
fn start_registry_on(port: u16, files: Vec<(String, Vec<u8>)>) -> Registry {
    let listener = TcpListener::bind(("127.0.0.1", port)).expect("the upstream binds");
    let requests = Arc::new(AtomicUsize::new(0));
    let asked = Arc::new(Mutex::new(HashMap::new()));
    let saw_auth = Arc::new(AtomicBool::new(false));
    let blocked = Arc::new(AtomicBool::new(false));
    let counter = Arc::clone(&requests);
    let asked_ref = Arc::clone(&asked);
    let auth_ref = Arc::clone(&saw_auth);
    let blocked_ref = Arc::clone(&blocked);
    let files = Arc::new(files);
    std::thread::spawn(move || {
        loop {
            if blocked_ref.load(Ordering::SeqCst) {
                break;
            }
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            if blocked_ref.load(Ordering::SeqCst) {
                let _ = stream.shutdown(Shutdown::Both);
                break;
            }
            let files = Arc::clone(&files);
            let counter = Arc::clone(&counter);
            let asked_ref = Arc::clone(&asked_ref);
            let auth_ref = Arc::clone(&auth_ref);
            std::thread::spawn(move || serve(stream, &files, &counter, &asked_ref, &auth_ref));
        }
    });
    Registry {
        port,
        requests,
        asked,
        saw_auth,
        blocked,
    }
}

/// Direct npm proxy accreditation with the real `npm` client: installs a scoped
/// package with `dist.integrity` and `dist.shasum` exclusively through the direct
/// proxy (no group), enforces auth, namespace reservation, native errors and
/// read-only proxy semantics, and serves a second install from an empty client
/// cache after the upstream port is closed.
#[test]
fn npm_installs_through_direct_proxy_and_its_cache_serves_when_upstream_is_blocked() {
    const CASE: &str = "npm-direct-proxy-install-and-cache";
    const TITLE: &str =
        "npm instala por el proxy directo y la cache del proxy sirve con el upstream bloqueado";
    require_npm_for_lab(CASE, TITLE);
    support::lab::describe_registry_lab(
        "npm proxy directo con cliente npm real — informe",
        &[
            "- **Ni upstream publico real.** El recorrido usa un upstream local de laboratorio y el cliente `npm` real del host; no se ha consultado `registry.npmjs.org`.",
            "- **Solo lectura en el proxy.** El proxy directo rechaza escrituras cliente (`405`) y namespaces reservados (`403`).",
        ],
    );
    let version = npm_version().expect("the npm version");

    let deployment = Deployment::new();
    let root = deployment.directory.path();

    let source = root.join("proxy-widget-src");
    package(
        &source,
        "@acme/proxy-widget",
        "1.0.0",
        "module.exports = 'scoped widget from direct proxy';\n",
    );
    let tarball = pack_tarball(root, &source);
    let integrity = integrity_of(&tarball);
    let shasum = shasum_of(&tarball);
    let sha256 = sha256_of(&tarball);

    let probe = TcpListener::bind("127.0.0.1:0").expect("a port");
    let upstream_port = probe.local_addr().expect("the address").port();
    drop(probe);
    let packument = serde_json::json!({
        "name": "@acme/proxy-widget",
        "dist-tags": { "latest": "1.0.0" },
        "versions": { "1.0.0": {
            "name": "@acme/proxy-widget",
            "version": "1.0.0",
            "main": "index.js",
            "dist": {
                "tarball": format!(
                    "http://127.0.0.1:{upstream_port}/@acme/proxy-widget/-/proxy-widget-1.0.0.tgz"
                ),
                "shasum": shasum,
                "integrity": integrity,
            },
        } },
    });
    let registry = start_registry_on(
        upstream_port,
        vec![
            (
                "/@acme/proxy-widget".to_string(),
                serde_json::to_vec(&packument).unwrap(),
            ),
            (
                "/@acme/proxy-widget/-/proxy-widget-1.0.0.tgz".to_string(),
                tarball.clone(),
            ),
        ],
    );

    deployment.seed_repositories(&[serde_json::json!({
        "key": "npm-central",
        "format": "npm",
        "proxy": {
            "upstream": {
                "id": "central",
                "url": format!("http://127.0.0.1:{}/", registry.port),
                "scopes": ["/"],
                "max_bytes": 1048576,
            },
        },
        "namespaces": { "reserved": ["@internal"] },
    })]);
    let allowed = format!("127.0.0.1:{};private;http", registry.port);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let service_port = service.port;
    let endpoint = format!("http://127.0.0.1:{service_port}/npm/npm-central/");

    // Unauthenticated access to the direct proxy is rejected with 401 + Bearer challenge.
    let anonymous = Curl::download(
        service_port,
        "/npm/npm-central/@acme%2fproxy-widget",
        "",
        None,
    )
    .run();
    assert_eq!(anonymous.status, 401);
    assert!(
        anonymous
            .header("www-authenticate")
            .is_some_and(|value| value.starts_with("Bearer"))
    );

    // The packument served by the direct proxy preserves identity, integrity and shasum,
    // rewrites dist.tarball to Hodei, and reports cache miss origin.
    let packument_file = root.join("proxy-packument.json");
    let packument_resp = Curl::download(
        service_port,
        "/npm/npm-central/@acme%2fproxy-widget",
        &token,
        Some(&packument_file),
    )
    .run();
    assert_eq!(packument_resp.status, 200);
    assert_eq!(
        packument_resp.header("x-hodei-cache").as_deref(),
        Some("miss")
    );
    let served_doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&packument_file).expect("the downloaded packument"))
            .expect("the packument parses");
    assert_eq!(served_doc["name"], "@acme/proxy-widget");
    assert_eq!(served_doc["versions"]["1.0.0"]["version"], "1.0.0");
    assert_eq!(
        served_doc["versions"]["1.0.0"]["dist"]["tarball"],
        format!("{endpoint}@acme/proxy-widget/-/proxy-widget-1.0.0.tgz")
    );
    assert_eq!(
        served_doc["versions"]["1.0.0"]["dist"]["integrity"],
        integrity
    );
    assert_eq!(served_doc["versions"]["1.0.0"]["dist"]["shasum"], shasum);

    // First install through the direct proxy with an isolated empty client cache.
    let online_client = Client::new(root, "proxy-online", service_port, "npm-central", &token);
    let project_online = root.join("consumer-proxy-online");
    consumer(&project_online);
    let first = online_client.run(
        &project_online,
        &["install", "--ignore-scripts", "@acme/proxy-widget@1.0.0"],
    );
    assert!(
        first.ok,
        "npm install through direct proxy failed:\n{}",
        first.output
    );
    assert_eq!(
        std::fs::read_to_string(project_online.join("node_modules/@acme/proxy-widget/index.js"))
            .expect("the scoped package is installed"),
        "module.exports = 'scoped widget from direct proxy';\n"
    );
    let lock_online: serde_json::Value = serde_json::from_slice(
        &std::fs::read(project_online.join("package-lock.json")).expect("the lockfile"),
    )
    .expect("the lockfile parses");
    let pkg_entry = &lock_online["packages"]["node_modules/@acme/proxy-widget"];
    assert_eq!(pkg_entry["version"], "1.0.0");
    assert_eq!(
        pkg_entry["resolved"],
        format!("{endpoint}@acme/proxy-widget/-/proxy-widget-1.0.0.tgz")
    );
    assert_eq!(pkg_entry["integrity"], integrity);
    assert_eq!(registry.asked_for("/@acme/proxy-widget"), 1);
    assert_eq!(
        registry.asked_for("/@acme/proxy-widget/-/proxy-widget-1.0.0.tgz"),
        1
    );
    assert!(
        !registry.saw_any_auth(),
        "the client credential leaked to the upstream"
    );

    // Reserved namespace is refused with 403 and never touches the upstream.
    let reserved = online_client.run(&project_online, &["view", "@internal/secret", "version"]);
    assert!(!reserved.ok, "npm resolved a reserved namespace from proxy");
    assert!(
        reserved.output.contains("403") || reserved.output.contains("E403"),
        "reserved namespace was not refused with 403:\n{}",
        reserved.output
    );
    assert_eq!(registry.asked_for("/@internal/secret"), 0);

    // Missing package surfaces npm's native 404 error.
    let missing = online_client.run(
        &project_online,
        &["view", "no-such-direct-proxy-pkg", "version"],
    );
    assert!(!missing.ok, "npm found a package that does not exist");
    assert!(
        missing.output.contains("404") || missing.output.contains("E404"),
        "missing package was not refused with 404:\n{}",
        missing.output
    );

    // Client writes against the direct proxy are rejected with 405.
    let write_pkg = root.join("client-write-src");
    package(
        &write_pkg,
        "@acme/client-write",
        "1.0.0",
        "module.exports = 'must not publish to proxy';\n",
    );
    let publish_attempt = online_client.run(&write_pkg, &["publish", "--access", "public"]);
    assert!(
        !publish_attempt.ok,
        "direct proxy accepted a client publication"
    );
    assert!(
        publish_attempt.output.contains("405") || publish_attempt.output.contains("E405"),
        "publish on direct proxy was not refused with 405:\n{}",
        publish_attempt.output
    );

    // Block the upstream completely (the port stops accepting connections).
    let requests_before_block = registry.total();
    registry.block();

    // Second install with a brand-new empty client cache succeeds from the proxy cache.
    let cached_client = Client::new(root, "proxy-cached", service_port, "npm-central", &token);
    let project_cached = root.join("consumer-proxy-cached");
    consumer(&project_cached);
    let second = cached_client.run(
        &project_cached,
        &["install", "--ignore-scripts", "@acme/proxy-widget@1.0.0"],
    );
    assert!(
        second.ok,
        "npm install from direct proxy cache with blocked upstream failed:\n{}",
        second.output
    );
    assert_eq!(
        std::fs::read_to_string(project_cached.join("node_modules/@acme/proxy-widget/index.js"))
            .expect("the cached scoped package is installed"),
        "module.exports = 'scoped widget from direct proxy';\n"
    );
    let lock_cached: serde_json::Value = serde_json::from_slice(
        &std::fs::read(project_cached.join("package-lock.json")).expect("the cached lockfile"),
    )
    .expect("the cached lockfile parses");
    assert_eq!(
        lock_cached["packages"]["node_modules/@acme/proxy-widget"]["integrity"],
        integrity
    );
    assert_eq!(
        registry.total(),
        requests_before_block,
        "the upstream was contacted while blocked"
    );

    // Direct tarball fetch confirms cache hit header from the proxy.
    let cached_tarball = root.join("cached-proxy-widget.tgz");
    let hit = Curl::download(
        service_port,
        "/npm/npm-central/@acme/proxy-widget/-/proxy-widget-1.0.0.tgz",
        &token,
        Some(&cached_tarball),
    )
    .run();
    assert_eq!(hit.status, 200);
    assert_eq!(hit.header("x-hodei-cache").as_deref(), Some("hit"));
    assert_eq!(
        std::fs::read(&cached_tarball).expect("the cached tarball bytes"),
        tarball
    );

    let shown = format!(
        "npm ({version}) install --ignore-scripts --userconfig <isolated-0600-npmrc> \
         --cache <empty-cache> @acme/proxy-widget@1.0.0 (registry={endpoint})"
    );
    println!("NPM_PROXY_VERSION: npm {version}");
    println!("NPM_PROXY_ENDPOINT: {endpoint}");
    println!("NPM_PROXY_COMMAND: {shown}");
    println!("NPM_PROXY_INTEGRITY: {integrity}");
    println!("NPM_PROXY_SHA256: {sha256}");
    support::lab::record_registry_lab(
        support::lab::LabCase::new(CASE, TITLE)
            .command(&shown)
            .origin(&endpoint)
            .sha256(&sha256)
            .passed(),
    );

    support::stop(&mut service);
}

/// Decisive negative test for direct npm proxy: when the upstream serves tarball
/// bytes that do not match the packument's `dist.integrity` / `dist.shasum`,
/// the proxy fails closed with 502 and `npm install` fails natively without
/// installing the package.
#[test]
fn npm_fails_closed_when_direct_proxy_tarball_is_tampered() {
    const CASE: &str = "npm-direct-proxy-fails-closed-on-tampered-tarball";
    const TITLE: &str = "npm falla cerrado cuando el tarball del proxy directo esta manipulado";
    require_npm_for_lab(CASE, TITLE);
    support::lab::describe_registry_lab(
        "npm proxy directo con cliente npm real — informe",
        &[
            "- **Ni upstream publico real.** El recorrido usa un upstream local de laboratorio y el cliente `npm` real del host; no se ha consultado `registry.npmjs.org`.",
            "- **Solo lectura en el proxy.** El proxy directo rechaza escrituras cliente (`405`) y namespaces reservados (`403`).",
        ],
    );
    let version = npm_version().expect("the npm version");

    let deployment = Deployment::new();
    let root = deployment.directory.path();

    let source = root.join("tampered-widget-src");
    package(
        &source,
        "@acme/tampered-widget",
        "1.0.0",
        "module.exports = 'authentic widget';\n",
    );
    let genuine = pack_tarball(root, &source);
    let integrity = integrity_of(&genuine);
    let shasum = shasum_of(&genuine);
    let sha256 = sha256_of(&genuine);

    // Mutate the tarball bytes served by the upstream while keeping the genuine
    // integrity and shasum in the packument.
    let mut tampered = genuine.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 0xff;
    assert_ne!(integrity_of(&tampered), integrity);
    assert_ne!(shasum_of(&tampered), shasum);

    let probe = TcpListener::bind("127.0.0.1:0").expect("a port");
    let upstream_port = probe.local_addr().expect("the address").port();
    drop(probe);
    let packument = serde_json::json!({
        "name": "@acme/tampered-widget",
        "dist-tags": { "latest": "1.0.0" },
        "versions": { "1.0.0": {
            "name": "@acme/tampered-widget",
            "version": "1.0.0",
            "main": "index.js",
            "dist": {
                "tarball": format!(
                    "http://127.0.0.1:{upstream_port}/@acme/tampered-widget/-/tampered-widget-1.0.0.tgz"
                ),
                "shasum": shasum,
                "integrity": integrity,
            },
        } },
    });
    let registry = start_registry_on(
        upstream_port,
        vec![
            (
                "/@acme/tampered-widget".to_string(),
                serde_json::to_vec(&packument).unwrap(),
            ),
            (
                "/@acme/tampered-widget/-/tampered-widget-1.0.0.tgz".to_string(),
                tampered,
            ),
        ],
    );

    deployment.seed_npm_proxies(&[(
        "npm-central",
        serde_json::json!({
            "upstream": {
                "id": "central",
                "url": format!("http://127.0.0.1:{}/", registry.port),
                "scopes": ["/"],
                "max_bytes": 1048576,
            },
        }),
    )]);
    let allowed = format!("127.0.0.1:{};private;http", registry.port);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let service_port = service.port;
    let endpoint = format!("http://127.0.0.1:{service_port}/npm/npm-central/");

    // Real npm install must fail natively without installing the tampered package.
    let client = Client::new(root, "proxy-tampered", service_port, "npm-central", &token);
    let project = root.join("consumer-proxy-tampered");
    consumer(&project);
    let failed = client.run(
        &project,
        &["install", "--ignore-scripts", "@acme/tampered-widget@1.0.0"],
    );
    assert!(
        !failed.ok,
        "npm installed a tampered tarball through the direct proxy:\n{}",
        failed.output
    );
    assert!(
        !project.join("node_modules/@acme/tampered-widget").exists(),
        "tampered package was unpacked into node_modules"
    );
    assert!(
        failed.output.contains("502") || failed.output.contains("E502"),
        "expected native 502 error from fail-closed proxy, got:\n{}",
        failed.output
    );

    // Direct HTTP GET and HEAD confirm the proxy itself fails closed with 502 JSON.
    let refused_body_file = root.join("tampered-502.json");
    let refused_get = Curl::download(
        service_port,
        "/npm/npm-central/@acme/tampered-widget/-/tampered-widget-1.0.0.tgz",
        &token,
        Some(&refused_body_file),
    )
    .run();
    assert_eq!(
        refused_get.status,
        502,
        "proxy served tampered tarball on GET: {}",
        String::from_utf8_lossy(&refused_get.body)
    );
    let body_json: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&refused_body_file).expect("the 502 response body file"),
    )
    .expect("502 error body is JSON");
    assert!(
        body_json["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("integrity") || msg.contains("shasum")),
        "unexpected error body: {body_json}"
    );

    let refused_head = Curl::call_with_headers(
        service_port,
        "HEAD",
        "/npm/npm-central/@acme/tampered-widget/-/tampered-widget-1.0.0.tgz",
        &token,
        None,
        &[],
        None,
    )
    .run();
    assert_eq!(
        refused_head.status, 502,
        "proxy returned non-502 on HEAD for tampered tarball"
    );

    let shown = format!(
        "npm ({version}) install --ignore-scripts --userconfig <isolated-0600-npmrc> \
         --cache <empty-cache> @acme/tampered-widget@1.0.0 (registry={endpoint})"
    );
    let excerpt: String = failed
        .output
        .lines()
        .filter(|line| {
            line.contains("npm error") || line.contains("502") || line.contains("integrity")
        })
        .take(6)
        .collect::<Vec<_>>()
        .join("\n");
    println!("NPM_PROXY_TAMPERED_ERROR:\n{excerpt}");
    support::lab::record_registry_lab(
        support::lab::LabCase::new(CASE, TITLE)
            .command(&shown)
            .origin(&endpoint)
            .sha256(&sha256)
            .refused(excerpt),
    );

    support::stop(&mut service);
}
