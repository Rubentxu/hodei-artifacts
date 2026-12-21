//! The CI segmentation has to describe the tests that actually exist.
//!
//! The pipeline splits the suite into a fast one, an integration one and an
//! infrastructure one. A list that drifts from the test suite is worse than
//! no segmentation: it looks like a guarantee and is not one. A test target
//! missing from every suite stops being run at all, and a suite naming a
//! target that does not exist fails the job for no reason.
//!
//! So the segmentation is checked against the files on disk, in both
//! directions.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn pipeline_path() -> PathBuf {
    manifest_dir().join("pipeline.kts")
}

/// The text of the pipeline.
fn pipeline_text() -> String {
    fs::read_to_string(pipeline_path())
        .unwrap_or_else(|error| panic!("cannot read the pipeline: {error}"))
}

/// The text of the pipeline without its comments.
///
/// A script named in a comment is not run: the limit of a suite that is out
/// of the pipeline is written in a comment, and a mention is not an
/// invocation.
fn without_comments(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    for line in text.lines() {
        let mut in_string = false;
        let mut escaped = false;
        let mut cut = line.len();
        for (index, character) in line.char_indices() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if character == '\\' {
                    escaped = true;
                } else if character == '"' {
                    in_string = false;
                }
                continue;
            }
            match character {
                '"' => in_string = true,
                '/' if line[index + 1..].starts_with('/') => {
                    cut = index;
                    break;
                }
                _ => {}
            }
        }
        kept.push_str(&line[..cut]);
        kept.push('\n');
    }
    kept
}

/// The shell scripts that the text names.
///
/// A script is named by its path inside `scripts`, and the name ends where
/// the path ends.
fn shell_scripts_named(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(position) = rest.find("scripts/") {
        rest = &rest[position + "scripts/".len()..];
        let name: String = rest
            .chars()
            .take_while(|character| {
                character.is_alphanumeric() || matches!(character, '.' | '_' | '-')
            })
            .collect();
        if name.ends_with(".sh") {
            found.push(format!("scripts/{name}"));
        }
    }
    found.sort();
    found.dedup();
    found
}

/// The integration test targets of every member of the workspace, by file
/// name without extension.
///
/// The members are read from the workspace manifest, not assumed: a crate that
/// joins the workspace brings its own test targets, and a target that belongs
/// to no suite stops being run at all. Looking only at the root package's
/// `tests` directory misses every target of every other member, which is
/// exactly how a suite of the member crates was dropped from the pipeline
/// without this test noticing.
fn test_targets() -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for member in workspace_members() {
        let tests = member.join("tests");
        let Ok(entries) = fs::read_dir(&tests) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|extension| extension == "rs")
                && let Some(name) = path.file_stem()
            {
                found.push(name.to_string_lossy().into_owned());
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

/// The directories of the members of the workspace.
///
/// The root package is the manifest itself; the rest are the paths the
/// workspace manifest names.
fn workspace_members() -> Vec<PathBuf> {
    let root = manifest_dir();
    let manifest = fs::read_to_string(root.join("Cargo.toml"))
        .unwrap_or_else(|error| panic!("cannot read the workspace manifest: {error}"));

    let mut members = vec![root.clone()];
    let mut inside = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with("members") {
            inside = true;
            continue;
        }
        if inside {
            if line.starts_with(']') {
                break;
            }
            let member = line.trim().trim_end_matches(',').trim();
            let member = member.trim_matches('"');
            if !member.is_empty() && !member.starts_with('#') {
                members.push(root.join(member));
            }
        }
    }
    members
}

/// The body of every stage of the pipeline, by the name the stage declares.
///
/// A stage is recognised by its `stage("...")` call, and its body is the
/// text between the braces that follow it. The braces are matched, and the
/// text of a string literal is skipped, so a brace inside a command does
/// not end the stage early.
fn stages_in_pipeline() -> BTreeMap<String, String> {
    let pipeline = pipeline_text();

    let mut stages: BTreeMap<String, String> = BTreeMap::new();
    let mut cursor = 0usize;
    while let Some(position) = pipeline[cursor..].find("stage(\"") {
        let start = cursor + position;
        let name_start = start + "stage(\"".len();
        let Some(name_end) = pipeline[name_start..].find('"') else {
            break;
        };
        let name = pipeline[name_start..name_start + name_end].to_string();
        let body_start = name_start + name_end + 1;
        let Some(end) = the_matching_brace(&pipeline[body_start..]) else {
            break;
        };
        stages.insert(name, pipeline[body_start..body_start + end].to_string());
        cursor = body_start + end;
    }
    stages
}

/// The position of the brace that closes the one that opens the text.
///
/// The text starts right after the name of a stage, so the first brace of
/// the stage opens it. A string literal is skipped whole: a brace inside a
/// command is a character, not a block.
fn the_matching_brace(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut index = 0usize;
    let mut in_string = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            if byte == b'\\' {
                index += 2;
                continue;
            }
            if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// The test targets each suite of the pipeline names.
///
/// A suite is a stage that runs tests; the targets are the `--test <name>`
/// flags of its commands.
fn suites_in_pipeline() -> BTreeMap<String, Vec<String>> {
    stages_in_pipeline()
        .into_iter()
        .filter(|(_, body)| body.contains("cargo test"))
        .map(|(name, body)| {
            let targets = collect_targets(&body);
            (name, targets)
        })
        .collect()
}

/// The `--test <name>` flags of one body.
///
/// The name is the identifier that follows the flag: it stops at the first
/// character that cannot be part of one, so the comma or the quote that
/// closes it in the source do not travel with it.
fn collect_targets(body: &str) -> Vec<String> {
    // A commented-out line assigns nothing: without stripping the comments
    // first, a target removed from the lists but left in a comment would
    // still count as belonging to the suite.
    let body = without_comments(body);
    let mut targets = Vec::new();
    let mut rest = body.as_str();
    while let Some(position) = rest.find("--test ") {
        rest = &rest[position + "--test ".len()..];
        let target: String = rest
            .chars()
            .take_while(|character| character.is_alphanumeric() || *character == '_')
            .collect();
        if !target.is_empty() {
            targets.push(target);
        }
    }
    targets
}

/// Whether a stage runs the whole workspace, without naming the targets.
///
/// The segmentation exists to stop a suite from being duplicated, and a
/// second `cargo test --workspace` without a target filter would run
/// everything again.
fn runs_the_whole_workspace(body: &str) -> bool {
    body.contains("cargo test --workspace") && !body.contains("--test ") && !body.contains("--doc")
}

/// Whether a stage is the opt-in isolation lane.
///
/// `nextest` runs the same workspace with per-test isolation, and the
/// binary suites need a single test thread to avoid contention.
/// It is not in the pipeline on purpose —it would duplicate the coverage
/// on every run— but it is a legitimate way of running the whole
/// workspace, so it is the one exemption.
fn is_the_isolation_lane(body: &str) -> bool {
    body.contains("cargo nextest run --workspace")
}

/// The names the suites are known by, as the pipeline spells them.
const FAST: &str = "fast (unit and contract)";
const INTEGRATION: &str = "integration (database)";
const INFRASTRUCTURE: &str = "infrastructure (boot and processes)";
/// The suites that boot the application on the graph profile against a real
/// Dgraph run here (HSP-314 F4 retired the embedded engine and its stage).
const DGRAPH: &str = "integration (dgraph)";

/// What the pipeline does with a shell suite of the release.
enum Disposition {
    /// The pipeline runs the suite in this stage.
    Run(&'static str),
    /// The suite is out of the pipeline, and this is why.
    OutOfScope(&'static str),
}

/// A shell suite of the release.
struct ShellSuite {
    /// The path of the script, relative to the root of the repository.
    script: &'static str,
    disposition: Disposition,
}

/// The shell suites of the release, and the disposition of each one.
///
/// A shell suite that the pipeline does not run does not run at all, and a
/// suite the pipeline names without a script behind it fails the job for no
/// reason. The registry declares both sides of the relation, so the two
/// directions can be checked against the pipeline and against the disk.
const RELEASE_SHELL_SUITES: &[ShellSuite] = &[
    ShellSuite {
        script: "scripts/test-install.sh",
        disposition: Disposition::Run(FAST),
    },
    ShellSuite {
        script: "scripts/test-publish-release.sh",
        disposition: Disposition::Run(INFRASTRUCTURE),
    },
    ShellSuite {
        script: "scripts/test-publish-chart.sh",
        disposition: Disposition::Run(INFRASTRUCTURE),
    },
    ShellSuite {
        script: "scripts/test-console-distribution.sh",
        disposition: Disposition::OutOfScope(
            "it needs podman, an alpha with ACL and the build of the frontend with npm, \
             and its cost does not fit the fast stage",
        ),
    },
];

/// The disposition of a shell suite, as the registry spells it.
fn describe(disposition: &Disposition) -> String {
    match disposition {
        Disposition::Run(stage) => format!("the stage `{stage}`"),
        Disposition::OutOfScope(_) => "out of the pipeline".to_string(),
    }
}

#[test]
fn a_commented_out_target_line_does_not_assign_the_target() {
    // A commented-out line names a target that no suite runs: counting it
    // would let a target deleted from the lists pass as assigned.
    let body = "\"--test present_target\",\n// \"--test commented_target\",\n";
    assert_eq!(collect_targets(body), vec!["present_target".to_string()]);
}

#[test]
fn every_test_target_belongs_to_exactly_one_suite() {
    let suites = suites_in_pipeline();
    let mut assigned: BTreeMap<String, Vec<&str>> = BTreeMap::new();

    for (suite, targets) in &suites {
        for target in targets {
            assigned
                .entry(target.clone())
                .or_default()
                .push(suite.as_str());
        }
    }

    let targets = test_targets();
    for target in &targets {
        let owners = assigned.get(target).map(Vec::as_slice).unwrap_or(&[]);
        assert!(
            owners.len() == 1,
            "the test target `{target}` belongs to {} suites ({owners:?}); it must belong to \
             exactly one, or the segmentation does not describe the suite",
            owners.len()
        );
    }
}

#[test]
fn every_suite_names_a_target_that_exists() {
    let suites = suites_in_pipeline();
    let targets = test_targets();
    for (suite, named) in &suites {
        for target in named {
            assert!(
                targets.contains(target),
                "the suite `{suite}` names the test target `{target}`, which does not exist; \
                 the segmentation would fail the job for no reason"
            );
        }
    }
}

#[test]
fn the_three_suites_are_the_ones_the_pipeline_declares() {
    let suites = suites_in_pipeline();
    for expected in [FAST, INTEGRATION, INFRASTRUCTURE, DGRAPH] {
        assert!(
            suites.contains_key(expected),
            "the pipeline must declare the suite `{expected}`; it declares {:?}",
            suites.keys().collect::<Vec<_>>()
        );
    }
}

#[test]
fn no_test_target_is_left_out_of_the_suites() {
    let suites = suites_in_pipeline();
    let named: Vec<&String> = suites.values().flatten().collect();
    let targets = test_targets();
    let missing: Vec<&String> = targets
        .iter()
        .filter(|target| !named.contains(target))
        .collect();
    assert!(
        missing.is_empty(),
        "these test targets are in no suite, so the CI would not run them: {missing:?}"
    );
}

/// The doctests are run by the pipeline.
///
/// They are not a test target, so no suite names them, and a segmentation
/// that forgot them would drop them silently: the guard cannot see a target
/// that is not one.
#[test]
fn the_pipeline_runs_the_doctests() {
    let stages = stages_in_pipeline();

    assert!(
        stages
            .values()
            .any(|body| body.contains("cargo test --workspace --doc")),
        "the pipeline must run the doctests; they are not a test target, so no suite names them"
    );
}

/// The pipeline must not run the whole suite twice: the segmentation exists
/// to stop a suite from being duplicated, and a second `--workspace` without
/// a target filter would run everything again.
#[test]
fn the_pipeline_does_not_run_the_whole_workspace_twice() {
    let stages = stages_in_pipeline();

    let whole_workspace = stages
        .iter()
        .filter(|(_, body)| runs_the_whole_workspace(body))
        .map(|(name, _)| name.clone())
        .collect::<Vec<_>>();

    assert_eq!(
        whole_workspace,
        Vec::<String>::new(),
        "these stages run `cargo test --workspace` without naming the targets, which runs the \
         whole suite again and undoes the segmentation"
    );
}

/// A stage must not run the whole workspace.
///
/// The isolation lane is the one exception: it exists to run the same
/// workspace with per-test isolation, and it is not in the pipeline on
/// purpose.
#[test]
fn no_stage_runs_the_whole_workspace() {
    let stages = stages_in_pipeline();

    let offenders: Vec<String> = stages
        .iter()
        .filter(|(_, body)| runs_the_whole_workspace(body))
        .filter(|(_, body)| !is_the_isolation_lane(body))
        .map(|(name, _)| name.clone())
        .collect();

    assert!(
        offenders.is_empty(),
        "these stages run the whole workspace, which undoes the segmentation behind the \
         segmentation's back: {offenders:?}"
    );
}

/// The suite lists are kept in one place, so a reviewer can see the whole
/// segmentation without reading three stages.
/// The inventory of the tests that are discovered and the suite each one
/// runs in.
///
/// The guard proves that the segmentation does not drift. The inventory says
/// what it actually is, in the log of the run, because a suite whose
/// contents nobody has read is a suite nobody maintains.
#[test]
fn the_inventory_of_the_discovered_tests_is_reported() {
    let targets = test_targets();
    let suites = suites_in_pipeline();

    let mut lines = Vec::new();
    for target in &targets {
        let suite = suites
            .iter()
            .find(|(_, list)| list.contains(target))
            .map(|(name, _)| name.clone())
            .unwrap_or_else(|| "NONE".to_string());
        lines.push(format!("  {target} -> {suite}"));
    }

    println!(
        "test inventory: {} target(s) discovered, {} suite(s) declared\n{}",
        targets.len(),
        suites.len(),
        lines.join("\n")
    );

    let shell: Vec<String> = RELEASE_SHELL_SUITES
        .iter()
        .map(|suite| format!("  {} -> {}", suite.script, describe(&suite.disposition)))
        .collect();
    println!(
        "shell suite inventory: {} suite(s) declared\n{}",
        RELEASE_SHELL_SUITES.len(),
        shell.join("\n")
    );

    assert!(
        !targets.is_empty(),
        "the workspace has test targets, so the inventory cannot be empty"
    );
}

#[test]
fn the_suites_are_listed_in_the_pipeline() {
    let suites = suites_in_pipeline();
    let fast = suites.get(FAST).expect("the fast suite");
    let integration = suites.get(INTEGRATION).expect("the integration suite");
    let infrastructure = suites
        .get(INFRASTRUCTURE)
        .expect("the infrastructure suite");

    assert!(
        !fast.is_empty() && !integration.is_empty() && !infrastructure.is_empty(),
        "the three suites must not be empty: {fast:?} {integration:?} {infrastructure:?}"
    );
}

/// The conformity report is the evidence of the black-box conformance, and
/// it is archived by the pipeline.
///
/// A report that only exists in a file of a machine is lost as soon as the
/// machine is cleaned, and a suite that passes without writing it has not
/// done its work: the pipeline fails when the report is missing.
#[test]
fn the_pipeline_archives_the_conformity_report() {
    let stages = stages_in_pipeline();
    // The conformity report is written by `raw_conformity_uat`, which boots
    // the application on the graph profile and so runs in the dgraph stage.
    let dgraph = stages.get(DGRAPH).expect("the dgraph suite");

    assert!(
        dgraph.contains("$uatRunRoot/raw-conformity.md"),
        "the dgraph stage must mention the conformity report"
    );
    assert!(
        dgraph.contains("archiveArtifacts"),
        "the dgraph stage must archive the conformity report"
    );
}

/// A report of a previous run must never be removed to validate this run.
#[test]
fn the_pipeline_preserves_other_conformity_reports() {
    let stages = stages_in_pipeline();
    let dgraph = stages.get(DGRAPH).expect("the dgraph suite");

    assert!(
        !dgraph.contains("rm -f target/uat/raw-conformity.md"),
        "the dgraph stage must not delete another run's report"
    );
    assert!(
        !stages.keys().any(|name| name.contains("legacy")),
        "the retired embedded-engine stage must not come back"
    );
}

/// The shell suites the pipeline has to run are run by it.
///
/// The direction of the suite to the pipeline: a suite that is declared to
/// run in a stage and that the stage does not run is a suite that runs
/// nowhere, and the regression it covers would reach the release without
/// anybody seeing it.
#[test]
fn the_release_shell_suites_are_run_by_the_pipeline() {
    let stages = stages_in_pipeline();

    for suite in RELEASE_SHELL_SUITES {
        let Disposition::Run(stage) = suite.disposition else {
            continue;
        };
        let body = stages
            .get(stage)
            .unwrap_or_else(|| panic!("the pipeline must declare the stage `{stage}`"));
        assert!(
            without_comments(body).contains(suite.script),
            "the pipeline must run the shell suite `{}` in the stage `{stage}`",
            suite.script
        );
    }
}

/// The shell suites of the release exist on disk.
///
/// The direction of the suite to the disk: a suite that is declared and that
/// is not there cannot run, and the pipeline would fail for a reason that
/// is not the code.
#[test]
fn every_release_shell_suite_exists() {
    for suite in RELEASE_SHELL_SUITES {
        let path = manifest_dir().join(suite.script);
        assert!(
            path.is_file(),
            "the shell suite `{}` is declared and there is no file at `{}`",
            suite.script,
            path.display()
        );
    }
}

/// Every shell script the pipeline runs exists on disk.
///
/// The direction of the pipeline to the disk: the pipeline names the script
/// of every step it runs, and a name without a file behind it fails the job
/// for no reason.
#[test]
fn every_shell_script_the_pipeline_runs_exists() {
    let pipeline = without_comments(&pipeline_text());

    for script in shell_scripts_named(&pipeline) {
        let path = manifest_dir().join(&script);
        assert!(
            path.is_file(),
            "the pipeline runs `{script}`, and there is no file at `{}`",
            path.display()
        );
    }
}

/// The suites that are out of the pipeline say why, and they stay out.
///
/// A limit that is not written is a limit that nobody respects: the reason
/// is declared here and it is written in the pipeline, where the reader of
/// the pipeline looks for it. A suite that is declared out of the pipeline
/// and that the pipeline runs anyway is a declaration that drifted.
#[test]
fn the_shell_suites_left_out_of_the_pipeline_declare_their_limit() {
    let raw = pipeline_text();
    let pipeline = without_comments(&raw);

    for suite in RELEASE_SHELL_SUITES {
        let Disposition::OutOfScope(reason) = suite.disposition else {
            continue;
        };
        assert!(
            !reason.trim().is_empty(),
            "the shell suite `{}` is out of the pipeline without a reason",
            suite.script
        );
        assert!(
            raw.contains(suite.script) && !pipeline.contains(suite.script),
            "the limit of the shell suite `{}` has to be written in the pipeline, and the \
             pipeline must not run it",
            suite.script
        );
    }
}
