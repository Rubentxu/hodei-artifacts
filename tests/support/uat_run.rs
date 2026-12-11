//! The isolation of the UAT evidence between runs.
//!
//! A run writes its evidence under `target/uat`, and the run that comes
//! after it must not be able to pass that evidence off as its own --and
//! it must not destroy it either. The evidence of a run is worth nothing
//! if the next run deletes it, and a verdict that reads the evidence of
//! another run is not a verdict.
//!
//! Three things are checked here:
//!
//! 1. The producer of the evidence writes inside the root of the run that
//!    is running, so two runs do not write over each other.
//! 2. The report that the pipeline checks is the one of this run: it is
//!    newer than the start of the run.
//! 3. Other runs remain untouched, including runs that are still writing.
//!
//! The commands of the pipeline are not re-written here: they are read
//! from `pipeline.kts` and executed as they are, so the check is about
//! the pipeline of the repository and not about a copy of it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// The pipeline of the repository.
fn the_pipeline() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("pipeline.kts");
    fs::read_to_string(&path).expect("the pipeline is read")
}

/// The command of the pipeline that follows a marker.
///
/// The marker is a comment of the pipeline, and the command is the `sh`
/// that comes right after it. The command is the concatenation of the
/// literals of the step, which is what the pipeline runs.
fn the_command_after(marker: &str) -> String {
    let pipeline = the_pipeline();
    let marker_at = pipeline
        .find(marker)
        .unwrap_or_else(|| panic!("the pipeline has the marker: {marker}"));
    let after = &pipeline[marker_at..];
    let step_at = after
        .find("sh(")
        .unwrap_or_else(|| panic!("the marker is followed by a step: {marker}"));
    the_literals(&after[step_at + "sh(".len()..])
}

/// The concatenation of the string literals of a Kotlin expression.
fn the_literals(expression: &str) -> String {
    let mut text = String::new();
    let mut piece = String::new();
    let mut characters = expression.chars();
    let mut depth = 0usize;
    let mut inside = false;
    while let Some(character) = characters.next() {
        if inside {
            match character {
                '\\' => {
                    let escaped = characters.next().unwrap_or('\\');
                    piece.push(match escaped {
                        'n' => '\n',
                        't' => '\t',
                        other => other,
                    });
                }
                '"' => {
                    inside = false;
                    text.push_str(&piece);
                    piece.clear();
                }
                other => piece.push(other),
            }
            continue;
        }
        match character {
            '"' => inside = true,
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    text
}

/// Runs a command of the pipeline in a sandbox.
fn run(sandbox: &Path, command: &str, root: &Path, run_id: &str) -> std::process::Output {
    Command::new("bash")
        .arg("-c")
        .arg(command)
        .current_dir(sandbox)
        .env("HODEI_UAT_ROOT", root)
        .env("HODEI_UAT_RUN_ID", run_id)
        .output()
        .expect("the command of the pipeline runs")
}

/// The root of a run inside a sandbox.
fn the_root(sandbox: &Path, run_id: &str) -> PathBuf {
    sandbox.join("target").join("uat").join("runs").join(run_id)
}

/// The evidence of a run, written as a producer would write it.
fn the_evidence(root: &Path, name: &str, content: &str) {
    fs::create_dir_all(root).expect("the root of the run is created");
    fs::write(root.join(name), content).expect("the evidence is written");
}

/// Both producers keep evidence under their own root and reject the old
/// shared-path mutation; no graph service or performance workload is run.
#[test]
fn approved_stack_and_perf_paths_are_isolated_under_concurrency() {
    let sandbox = tempfile::tempdir().expect("sandbox");
    let roots = [
        the_root(sandbox.path(), "run-a"),
        the_root(sandbox.path(), "run-b"),
    ];
    let foreign = sandbox.path().join("foreign.txt");
    fs::write(&foreign, "keep").unwrap();
    let threads: Vec<_> = roots
        .iter()
        .enumerate()
        .map(|(index, root)| {
            let root = root.clone();
            std::thread::spawn(move || {
                let report =
                    super::support::write_approved_stack_evidence(&root, &format!("stack-{index}"))
                        .unwrap();
                let perf = super::support::perf_report_path(Some(root.into_os_string()));
                fs::create_dir_all(perf.parent().unwrap()).unwrap();
                fs::write(&perf, format!("perf-{index}")).unwrap();
                (report, perf)
            })
        })
        .collect();
    let outputs: Vec<_> = threads
        .into_iter()
        .map(|thread| thread.join().unwrap())
        .collect();
    assert_ne!(outputs[0].0, outputs[1].0);
    assert_ne!(outputs[0].1, outputs[1].1);
    for (index, (report, perf)) in outputs.iter().enumerate() {
        assert!(report.starts_with(&roots[index]));
        assert!(perf.starts_with(&roots[index]));
        assert_eq!(
            fs::read_to_string(report).unwrap(),
            format!("stack-{index}")
        );
        assert_eq!(fs::read_to_string(perf).unwrap(), format!("perf-{index}"));
    }
    assert_eq!(fs::read_to_string(foreign).unwrap(), "keep");
    // Mutation: the former fixed path is outside both distinct run roots.
    let mutant = super::support::perf_report_path(None);
    assert!(!mutant.starts_with(&roots[0]) && !mutant.starts_with(&roots[1]));
    let shared_mutant = sandbox.path().join("target/hsp381-approved-stack.txt");
    assert!(!shared_mutant.starts_with(&roots[0]) && !shared_mutant.starts_with(&roots[1]));
}

/// The producer of the evidence writes inside the root of the run that is
/// running.
///
/// The test binary is run again with the root of a run in its environment,
/// and it says where the report would land: the answer is the root of the
/// run, not the place of always.
#[test]
fn the_producer_writes_inside_the_root_of_the_run() {
    let root = "target/uat/runs/the-run-under-test";
    let output = Command::new(std::env::current_exe().expect("the test binary"))
        .args([
            "--exact",
            "uat_run::the_probe_reports_the_path_of_the_report",
            "--nocapture",
        ])
        .env("HODEI_UAT_ROOT", root)
        .env("HODEI_UAT_PROBE", "1")
        .output()
        .expect("the probe runs");
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(
        printed.contains(root),
        "the report of the run is written in the root of the run: {printed}"
    );
}

/// The probe: it prints where the report would land.
#[test]
fn the_probe_reports_the_path_of_the_report() {
    if std::env::var_os("HODEI_UAT_PROBE").is_none() {
        return;
    }
    println!("{}", crate::support::Report::the_path().display());
}

/// Two consecutive runs do not write over each other.
#[test]
fn two_consecutive_runs_do_not_write_over_each_other() {
    let workspace = crate::support::the_workspace_root();
    let first = crate::support::the_uat_root_of(Some("target/uat/runs/the-first-run".into()));
    let second = crate::support::the_uat_root_of(Some("target/uat/runs/the-second-run".into()));
    assert_ne!(first, second, "two runs do not share the root");
    for root in [&first, &second] {
        assert!(
            root.starts_with(&workspace),
            "the root of a run is under the root of the workspace: {root:?}"
        );
        assert!(
            root.to_string_lossy().contains("runs/"),
            "the root of a run is under the runs of the UAT: {root:?}"
        );
    }
    // And without the environment the root is the place of always: a run
    // started by hand writes where it always wrote.
    let default = crate::support::the_uat_root_of(None);
    assert_eq!(default, workspace.join("target").join("uat"));
}

/// The report that the pipeline checks is the report of this run.
///
/// The command is the one of the pipeline: a report that is not there, or
/// a report that is older than the start of the run, fails it.
#[test]
fn the_report_that_is_checked_is_the_report_of_this_run() {
    let command = the_command_after("// UAT-EVIDENCE-FRESHNESS:");
    let sandbox = tempfile::tempdir().expect("a sandbox");
    let root = the_root(sandbox.path(), "the-run");

    // A report that is not there is not the evidence of this run.
    fs::create_dir_all(&root).expect("the root of the run is created");
    let outcome = run(sandbox.path(), &command, &root, "the-run");
    assert!(
        !outcome.status.success(),
        "a report that is not there fails the check"
    );

    // A report of a previous run is not the evidence of this run.
    the_evidence(&root, "raw-conformity.md", "# the report of another run\n");
    std::thread::sleep(Duration::from_millis(1100));
    fs::write(root.join("started-at"), "").expect("the start of the run is stamped");
    let outcome = run(sandbox.path(), &command, &root, "the-run");
    assert!(
        !outcome.status.success(),
        "a report of another run fails the check"
    );

    // The report of this run passes.
    std::thread::sleep(Duration::from_millis(1100));
    the_evidence(&root, "raw-conformity.md", "# the report of this run\n");
    let outcome = run(sandbox.path(), &command, &root, "the-run");
    assert!(
        outcome.status.success(),
        "the report of this run passes the check: {}",
        String::from_utf8_lossy(&outcome.stderr)
    );
}

/// The evidence of the previous runs is archived, not destroyed.
///
/// The command is the one of the step that used to delete the evidence of
/// the UAT: after it, the evidence of the previous run is still on disk.
#[test]
fn the_evidence_of_the_previous_runs_is_archived_and_not_destroyed() {
    let command = the_command_after("// UAT-EVIDENCE-ARCHIVE:");
    let sandbox = tempfile::tempdir().expect("a sandbox");
    let previous = the_root(sandbox.path(), "the-previous-run");
    let current = the_root(sandbox.path(), "the-current-run");
    the_evidence(
        &previous,
        "raw-conformity.md",
        "# the evidence of the previous run\n",
    );
    the_evidence(
        &current,
        "raw-conformity.md",
        "# the evidence of this run\n",
    );

    let outcome = run(sandbox.path(), &command, &current, "the-current-run");
    assert!(
        outcome.status.success(),
        "the step that used to delete the evidence runs: {}",
        String::from_utf8_lossy(&outcome.stderr)
    );

    let archived = previous.join("raw-conformity.md");
    assert!(
        archived.is_file(),
        "the evidence of the previous run is still on disk: {archived:?}"
    );
    assert_eq!(
        fs::read_to_string(&archived).expect("the archived evidence is read"),
        "# the evidence of the previous run\n"
    );
    assert!(
        current.join("raw-conformity.md").is_file(),
        "the evidence of this run is still where it is"
    );
}

/// The pipeline does not destroy the evidence of the UAT.
#[test]
fn the_pipeline_does_not_destroy_the_evidence_of_the_uat() {
    let pipeline = the_pipeline();
    assert!(
        !pipeline.contains("rm -rf target/uat"),
        "the pipeline does not wipe the evidence of the UAT"
    );
    assert!(
        pipeline.contains("target/uat-archive"),
        "the pipeline archives the evidence of the runs that came before"
    );
}
