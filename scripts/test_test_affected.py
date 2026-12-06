#!/usr/bin/env python3
"""Unit tests for `scripts/test-affected.py` (HSP-343 AC2/AC3)."""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

SCRIPT_PATH = Path(__file__).resolve().parent / "test-affected.py"
SHELL_SCRIPT_PATH = Path(__file__).resolve().parent / "test-affected.sh"
COST_HISTORY_PATH = Path(__file__).resolve().parent / "test-cost-history.py"
REPO_ROOT = SCRIPT_PATH.parent.parent


def load_module():
    spec = importlib.util.spec_from_file_location("test_affected_planner", SCRIPT_PATH)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


planner = load_module()


def _fake_metadata(root: Path) -> dict:
    return {
        "packages": [
            {
                "name": "kernel",
                "manifest_path": str(root / "crates" / "kernel" / "Cargo.toml"),
                "targets": [
                    {"name": "kernel", "kind": ["lib"], "src_path": str(root / "crates" / "kernel" / "src" / "lib.rs")},
                    {
                        "name": "kernel_contract",
                        "kind": ["test"],
                        "src_path": str(root / "crates" / "kernel" / "tests" / "kernel_contract.rs"),
                    },
                ],
                "dependencies": [],
            },
            {
                "name": "hodei-policies",
                "manifest_path": str(root / "crates" / "hodei-policies" / "Cargo.toml"),
                "targets": [
                    {
                        "name": "hodei_policies",
                        "kind": ["lib"],
                        "src_path": str(root / "crates" / "hodei-policies" / "src" / "lib.rs"),
                    },
                    {
                        "name": "policy_contract",
                        "kind": ["test"],
                        "src_path": str(root / "crates" / "hodei-policies" / "tests" / "policy_contract.rs"),
                    },
                ],
                "dependencies": [{"name": "cedar-policy"}],
            },
            {
                "name": "hodei-artifacts-api",
                "manifest_path": str(root / "Cargo.toml"),
                "targets": [
                    {"name": "hodei_artifacts_api", "kind": ["lib"], "src_path": str(root / "src" / "lib.rs")},
                    {"name": "ci_suites", "kind": ["test"], "src_path": str(root / "tests" / "ci_suites.rs")},
                    {
                        "name": "test_affected_selection",
                        "kind": ["test"],
                        "src_path": str(root / "tests" / "test_affected_selection.rs"),
                    },
                    {
                        "name": "hsp189_dgraph_graph_it",
                        "kind": ["test"],
                        "src_path": str(root / "tests" / "hsp189_dgraph_graph_it.rs"),
                    },
                ],
                "dependencies": [
                    {"name": "kernel", "path": str(root / "crates" / "kernel")},
                    {"name": "hodei-policies", "path": str(root / "crates" / "hodei-policies")},
                ],
            },
        ]
    }


def _make_args(root: Path, mode: str = "selective") -> argparse.Namespace:
    return argparse.Namespace(
        root=str(root),
        base_requested="main",
        base_commit="base000",
        merge_base="base000",
        commit="head111",
        branch="feat/test",
        fmt=1,
        clippy=1,
        tests=1,
        force_openapi=0,
        mode=mode,
    )


def _plan_for(root: Path, files: list[str], mode: str = "selective") -> dict:
    meta = _fake_metadata(root)
    with mock.patch.object(planner, "load_metadata", return_value=meta):
        return planner.build_plan(_make_args(root, mode=mode), files)


class FailClosedGlobalAndUnclassifiedTests(unittest.TestCase):
    def test_global_changes_escalate_fail_closed_to_all_crates(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for global_file, expected_cause in (
                ("Cargo.toml", "workspace-manifest"),
                ("Cargo.lock", "lockfile"),
                ("rust-toolchain.toml", "toolchain"),
                (".cargo/config.toml", "toolchain"),
                ("clippy.toml", "toolchain"),
            ):
                plan = _plan_for(root, [global_file])
                causes = {c["cause"] for c in plan["causes"]}
                self.assertIn(expected_cause, causes, global_file)
                self.assertEqual(plan["execution_mode"], "full", global_file)
                self.assertTrue(plan["escalation_reasons"], global_file)
                affected = {c["name"] for c in plan["affected_crates"]}
                self.assertEqual(affected, {"kernel", "hodei-policies", "hodei-artifacts-api"}, global_file)
                test_gates = {g["gate"] for g in plan["gates"] if g["kind"] == "test"}
                self.assertEqual(
                    test_gates,
                    {"test:kernel", "test:hodei-policies", "test:hodei-artifacts-api"},
                    global_file,
                )

    def test_root_lib_rs_and_pipeline_kts_never_give_empty_plan(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            lib_plan = _plan_for(root, ["src/lib.rs"])
            self.assertIn("test:hodei-artifacts-api", {g["gate"] for g in lib_plan["gates"]})

            pipe_plan = _plan_for(root, ["pipeline.kts"])
            self.assertEqual({g["gate"] for g in pipe_plan["gates"]}, {"ci_suites"})

    def test_unclassified_non_doc_files_escalate_fail_closed_never_false_green(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for unknown_file in (
                "deploy/dgraph/compose.yaml",
                "Makefile",
                "migrations/001_init.sql",
                "scripts/unknown-helper.sh",
            ):
                plan = _plan_for(root, [unknown_file])
                causes = {c["cause"]: c for c in plan["causes"]}
                self.assertIn("unclassified", causes, unknown_file)
                self.assertIn(unknown_file, causes["unclassified"]["files"])
                self.assertEqual(plan["execution_mode"], "full", unknown_file)
                self.assertTrue(
                    any(unknown_file in r for r in plan["escalation_reasons"]),
                    f"explicit reason must name {unknown_file}: {plan['escalation_reasons']}",
                )
                affected = {c["name"] for c in plan["affected_crates"]}
                self.assertEqual(affected, {"kernel", "hodei-policies", "hodei-artifacts-api"})
                self.assertTrue(plan["gates"], f"{unknown_file} must never yield empty gates")

    def test_pure_documentation_files_remain_no_op_and_orphan_rs_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            doc_plan = _plan_for(root, ["README.md", "crates/kernel/README.md", "LICENSE"])
            self.assertEqual(doc_plan["gates"], [])
            self.assertEqual([c["cause"] for c in doc_plan["causes"]], ["docs"])

            with self.assertRaises(SystemExit) as ctx:
                _plan_for(root, ["stray/unowned.rs"])
            self.assertEqual(ctx.exception.code, 2)


class StrictDeduplicationAndCompileOnceTests(unittest.TestCase):
    def test_overlapping_rules_deduplicate_ci_suites_and_test_affected_selection(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = _plan_for(root, ["src/lib.rs", "pipeline.kts", "scripts/test-affected.py"])
            gate_names = [g["gate"] for g in plan["gates"]]
            # No duplicate gate names
            self.assertEqual(len(gate_names), len(set(gate_names)))
            # Narrow gates already covered by test:hodei-artifacts-api are subsumed, not run twice.
            self.assertIn("test:hodei-artifacts-api", gate_names)
            self.assertNotIn("ci_suites", gate_names)
            self.assertNotIn("test_affected_selection", gate_names)
            self.assertIn("scripts:python", gate_names)

            subsumed = {item["gate"]: item["subsumed_by"] for item in plan["deduplicated_gates"]}
            self.assertEqual(subsumed["ci_suites"], "test:hodei-artifacts-api")
            self.assertEqual(subsumed["test_affected_selection"], "test:hodei-artifacts-api")

            # Every selected target appears exactly once.
            target_keys = [(t["package"], t["target"]) for t in plan["selected_targets"]]
            self.assertEqual(len(target_keys), len(set(target_keys)))

    def test_deduplicate_targets_merges_reasons_and_keeps_exclusive_fail_closed(self):
        deduped = planner.deduplicate_targets(
            [
                {
                    "package": "api",
                    "target": "shared_target",
                    "isolation": "isolated",
                    "parallelizable": True,
                    "shared_resources": [],
                    "test_threads": None,
                    "reason": "rule A",
                },
                {
                    "package": "api",
                    "target": "shared_target",
                    "isolation": "exclusive",
                    "parallelizable": False,
                    "shared_resources": ["dgraph", "ports"],
                    "test_threads": 1,
                    "reason": "rule B",
                },
                {
                    "package": "kernel",
                    "target": "unit_a",
                    "isolation": "isolated",
                    "parallelizable": True,
                    "shared_resources": [],
                    "test_threads": None,
                    "reason": "rule C",
                },
            ]
        )
        self.assertEqual(len(deduped), 2)
        shared = next(t for t in deduped if t["target"] == "shared_target")
        self.assertEqual(shared["isolation"], "exclusive")
        self.assertFalse(shared["parallelizable"])
        self.assertEqual(shared["shared_resources"], ["dgraph", "ports"])
        self.assertEqual(shared["test_threads"], 1)
        self.assertEqual(shared["reasons"], ["rule A", "rule B"])

    def test_compile_plan_groups_compatible_crates_into_single_no_run_command(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = _plan_for(root, ["crates/kernel/src/lib.rs"])
            self.assertEqual(len(plan["compile_plan"]), 1)
            cmd = plan["compile_plan"][0]["command"]
            self.assertTrue(cmd.startswith("cargo test --no-run "))
            self.assertIn("-p kernel", cmd)
            self.assertIn("-p hodei-artifacts-api", cmd)


class ResourceIsolationTests(unittest.TestCase):
    def test_isolated_suites_parallelizable_and_exclusive_suites_serialized(self):
        for isolated_suite in (
            "fast (unit and contract)",
            "integration (database)",
            "fast doctests",
            "scripts (python contracts)",
            "contract (openapi)",
        ):
            info = planner.classify_suite_resources(isolated_suite)
            self.assertEqual(info["isolation"], "isolated", isolated_suite)
            self.assertTrue(info["parallelizable"], isolated_suite)
            self.assertEqual(info["shared_resources"], [], isolated_suite)

        for exclusive_suite in (
            "integration (dgraph)",
            "infrastructure (boot and processes)",
            "e2e (real clients and conformance)",
            "unknown-new-suite",
        ):
            info = planner.classify_suite_resources(exclusive_suite)
            self.assertEqual(info["isolation"], "exclusive", exclusive_suite)
            self.assertFalse(info["parallelizable"], exclusive_suite)
            self.assertTrue(info["shared_resources"], exclusive_suite)
            self.assertEqual(info["test_threads"], 1, exclusive_suite)

    def test_plan_assigns_isolated_crates_to_parallel_lane_and_dgraph_crates_to_serial_lane(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = _plan_for(root, ["crates/kernel/src/lib.rs", "compose.yaml"])
            by_gate = {g["gate"]: g for g in plan["gates"]}

            self.assertEqual(by_gate["test:kernel"]["isolation"], "isolated")
            self.assertTrue(by_gate["test:kernel"]["parallelizable"])
            self.assertIn("test:kernel", plan["lanes"]["parallel_isolated"])

            # hodei-artifacts-api includes hsp189_dgraph_graph_it -> forced serial exclusive
            self.assertEqual(by_gate["test:hodei-artifacts-api"]["isolation"], "exclusive")
            self.assertFalse(by_gate["test:hodei-artifacts-api"]["parallelizable"])
            self.assertIn("dgraph", by_gate["test:hodei-artifacts-api"]["shared_resources"])
            self.assertIn("test:hodei-artifacts-api", plan["lanes"]["serial_exclusive"])

            # compose-smoke uses Podman + ports -> forced serial exclusive
            self.assertEqual(by_gate["compose-smoke"]["isolation"], "exclusive")
            self.assertFalse(by_gate["compose-smoke"]["parallelizable"])
            self.assertIn("podman", by_gate["compose-smoke"]["shared_resources"])
            self.assertIn("compose-smoke", plan["lanes"]["serial_exclusive"])

    def test_real_pipeline_kts_targets_have_zero_duplicates_across_suites(self):
        suites = planner.parse_pipeline_suites(str(REPO_ROOT))
        self.assertIn("fast (unit and contract)", suites)
        self.assertIn("integration (database)", suites)
        self.assertIn("integration (dgraph)", suites)
        self.assertIn("infrastructure (boot and processes)", suites)
        all_targets = [t for targets in suites.values() for t in targets]
        self.assertEqual(len(all_targets), len(set(all_targets)))


def _make_executor_repo(
    root: Path,
    plan_template: dict,
    cargo_py_body: str,
    extra_files: dict[str, str] | None = None,
) -> tuple[Path, Path]:
    """Build a throwaway git repo running the real `scripts/test-affected.sh` with a controlled plan."""
    scripts_dir = root / "scripts"
    scripts_dir.mkdir(parents=True, exist_ok=True)
    (scripts_dir / "test-affected.sh").write_text(
        SHELL_SCRIPT_PATH.read_text(encoding="utf-8"), encoding="utf-8"
    )
    (scripts_dir / "real-planner.py").write_text(
        SCRIPT_PATH.read_text(encoding="utf-8"), encoding="utf-8"
    )
    (scripts_dir / "test-cost-history.py").write_text(
        COST_HISTORY_PATH.read_text(encoding="utf-8"), encoding="utf-8"
    )

    plan_json_path = root / "plan-fixture.json"
    plan_json_path.write_text(json.dumps(plan_template, indent=2), encoding="utf-8")

    # Stub only `plan`; delegate `explain` and `report` to the real planner.
    (scripts_dir / "test-affected.py").write_text(
        "import json, runpy, sys\n"
        "cmd = sys.argv[1]\n"
        "if cmd == 'plan':\n"
        "    a = sys.argv\n"
        "    out = a[a.index('--out') + 1]\n"
        "    tsv = a[a.index('--tsv') + 1]\n"
        f"    plan = json.load(open(r'{plan_json_path}', encoding='utf-8'))\n"
        "    plan.setdefault('schema', 'hodei.test-affected/v1')\n"
        "    plan.setdefault('execution_mode', 'selective')\n"
        "    plan.setdefault('escalation_reasons', [])\n"
        "    plan.setdefault('repository', {'commit': 'a' * 40, 'branch': 'feat/test', 'base': {'commit': 'b' * 40}})\n"
        "    plan.setdefault('causes', [])\n"
        "    plan.setdefault('affected_crates', [])\n"
        "    for c in plan['affected_crates']:\n"
        "        c.setdefault('scope', 'direct')\n"
        "        c.setdefault('reason', 'fixture change')\n"
        "    with open(out, 'w', encoding='utf-8') as f:\n"
        "        json.dump(plan, f, indent=2)\n"
        "    with open(tsv, 'w', encoding='utf-8') as f:\n"
        "        for g in plan['gates']:\n"
        "            f.write('\\t'.join([g['gate'], g['kind'], g.get('package') or '-', g['command'], g['reason']]) + '\\n')\n"
        "else:\n"
        "    sys.argv = ['real-planner.py'] + sys.argv[1:]\n"
        f"    runpy.run_path(r'{scripts_dir / 'real-planner.py'}', run_name='__main__')\n",
        encoding="utf-8",
    )

    if extra_files:
        for rel_path, content in extra_files.items():
            full = root / rel_path
            full.parent.mkdir(parents=True, exist_ok=True)
            full.write_text(content, encoding="utf-8")
            if rel_path.endswith(".sh"):
                full.chmod(0o755)

    bin_dir = root / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    cargo_path = bin_dir / "cargo"
    cargo_path.write_text(
        f"#!{sys.executable}\n" + cargo_py_body,
        encoding="utf-8",
    )
    cargo_path.chmod(0o755)

    trace_dir = root / "trace"
    trace_dir.mkdir(parents=True, exist_ok=True)

    genv = {**os.environ, "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_SYSTEM": os.devnull}
    git = ["git", "-C", str(root), "-c", "user.email=t@example.test", "-c", "user.name=t"]
    subprocess.run(["git", "init", "-q", "-b", "main", str(root)], check=True, env=genv)
    tree = subprocess.run([*git, "write-tree"], capture_output=True, text=True, check=True, env=genv).stdout.strip()
    commit = subprocess.run(
        [*git, "commit-tree", tree, "-m", "init"], capture_output=True, text=True, check=True, env=genv
    ).stdout.strip()
    subprocess.run([*git, "update-ref", "refs/heads/main", commit], check=True, env=genv)
    return bin_dir, trace_dir


def _affected_sh_env(
    root: Path,
    bin_dir: Path,
    trace_dir: Path,
    extra_env: dict[str, str] | None = None,
) -> dict:
    env = {
        **os.environ,
        "PATH": f"{bin_dir}:{os.environ['PATH']}",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_CONFIG_SYSTEM": os.devnull,
        "TRACE_DIR": str(trace_dir),
    }
    if extra_env:
        env.update(extra_env)
    return env


def _affected_sh_cmd(root: Path, extra_args: list[str] | None = None) -> list[str]:
    cmd = ["bash", str(root / "scripts" / "test-affected.sh"), "--no-bounded"]
    if extra_args:
        cmd.extend(extra_args)
    cmd.append("main")
    return cmd


def _run_affected_sh(
    root: Path,
    bin_dir: Path,
    trace_dir: Path,
    extra_args: list[str] | None = None,
    extra_env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess:
    env = _affected_sh_env(root, bin_dir, trace_dir, extra_env)
    cmd = _affected_sh_cmd(root, extra_args)
    return subprocess.run(cmd, capture_output=True, text=True, cwd=root, env=env)


def _start_affected_sh(
    root: Path,
    bin_dir: Path,
    trace_dir: Path,
    extra_args: list[str] | None = None,
    extra_env: dict[str, str] | None = None,
    deliverable_sigint: bool = False,
) -> subprocess.Popen:
    """Start the executor script asynchronously (concurrent-run tests).

    With deliverable_sigint the child resets SIGINT to SIG_DFL: a bash
    started as an asynchronous command (no job control) IGNORES SIGINT,
    and signals ignored on entry cannot be trapped — so an INT test that
    runs under the executor's own background step would otherwise be
    proving nothing about INT delivery.
    """
    env = _affected_sh_env(root, bin_dir, trace_dir, extra_env)
    cmd = _affected_sh_cmd(root, extra_args)
    popen_kwargs: dict = {}
    if deliverable_sigint:

        def _reset_sigint() -> None:
            signal.signal(signal.SIGINT, signal.SIG_DFL)

        popen_kwargs["preexec_fn"] = _reset_sigint
    return subprocess.Popen(
        cmd,
        cwd=root,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        **popen_kwargs,
    )


def _read_run_reports(root: Path) -> list[Path]:
    """Every run report the checkout holds: one per isolated run directory."""
    base = root / "target" / "test-affected"
    if not base.exists():
        return []
    return sorted(base.rglob("report.json"))


def _read_log_files(root: Path, name: str) -> list[Path]:
    base = root / "target" / "test-affected"
    if not base.exists():
        return []
    return sorted(base.rglob(name))


def _only_report(root: Path) -> Path:
    """The single run report a non-concurrent invocation leaves behind."""
    reports = _read_run_reports(root)
    assert len(reports) == 1, f"expected exactly one run report, found {reports}"
    return reports[0]


def _read_trace_events(trace_dir: Path) -> list[dict]:
    events_file = trace_dir / "events.jsonl"
    if not events_file.exists():
        return []
    return [
        json.loads(line)
        for line in events_file.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


class ShellExecutorIntegrationTests(unittest.TestCase):
    def test_compile_plan_runs_once_parallel_overlaps_with_bounded_jobs_and_serial_never_overlaps(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = {
                "affected_crates": [
                    {"name": "alpha"},
                    {"name": "beta"},
                    {"name": "gamma"},
                    {"name": "delta"},
                    {"name": "dgraph_a"},
                    {"name": "dgraph_b"},
                ],
                "gates": [
                    {
                        "gate": "test:alpha",
                        "kind": "test",
                        "package": "alpha",
                        "command": "cargo test -p alpha",
                        "reason": "alpha changed",
                        "compile_group": "default-profile",
                        "isolation": "isolated",
                        "parallelizable": True,
                        "shared_resources": [],
                        "test_threads": None,
                    },
                    {
                        "gate": "test:beta",
                        "kind": "test",
                        "package": "beta",
                        "command": "cargo test -p beta",
                        "reason": "beta changed",
                        "compile_group": "default-profile",
                        "isolation": "isolated",
                        "parallelizable": True,
                        "shared_resources": [],
                        "test_threads": None,
                    },
                    {
                        "gate": "test:gamma",
                        "kind": "test",
                        "package": "gamma",
                        "command": "cargo test -p gamma",
                        "reason": "gamma changed",
                        "compile_group": "default-profile",
                        "isolation": "isolated",
                        "parallelizable": True,
                        "shared_resources": [],
                        "test_threads": None,
                    },
                    {
                        "gate": "test:delta",
                        "kind": "test",
                        "package": "delta",
                        "command": "cargo test -p delta",
                        "reason": "delta changed",
                        "compile_group": "default-profile",
                        "isolation": "isolated",
                        "parallelizable": True,
                        "shared_resources": [],
                        "test_threads": None,
                    },
                    {
                        "gate": "test:dgraph_a",
                        "kind": "test",
                        "package": "dgraph_a",
                        "command": "cargo test -p dgraph_a",
                        "reason": "dgraph_a exclusive",
                        "compile_group": "default-profile",
                        "isolation": "exclusive",
                        "parallelizable": False,
                        "shared_resources": ["dgraph", "ports"],
                        "test_threads": 1,
                    },
                    {
                        "gate": "test:dgraph_b",
                        "kind": "test",
                        "package": "dgraph_b",
                        "command": "cargo test -p dgraph_b",
                        "reason": "dgraph_b exclusive",
                        "compile_group": "default-profile",
                        "isolation": "exclusive",
                        "parallelizable": False,
                        "shared_resources": ["dgraph", "ports"],
                        "test_threads": 1,
                    },
                    {
                        "gate": "compose-smoke",
                        "kind": "compose",
                        "package": None,
                        "command": "bash scripts/compose-smoke.sh",
                        "reason": "compose exclusive",
                        "compile_group": None,
                        "isolation": "exclusive",
                        "parallelizable": False,
                        "shared_resources": ["podman", "ports"],
                        "test_threads": 1,
                    },
                ],
                "compile_plan": [
                    {
                        "group": "default-profile",
                        "features": "default",
                        "profile": "test",
                        "command": "cargo test --no-run -p alpha -p beta -p delta -p dgraph_a -p dgraph_b -p gamma",
                        "gates": [
                            "test:alpha",
                            "test:beta",
                            "test:gamma",
                            "test:delta",
                            "test:dgraph_a",
                            "test:dgraph_b",
                        ],
                    }
                ],
                "lanes": {
                    "parallel_isolated": ["test:alpha", "test:beta", "test:gamma", "test:delta"],
                    "serial_exclusive": ["test:dgraph_a", "test:dgraph_b", "compose-smoke"],
                },
            }

            cargo_py = """
import fcntl, json, os, sys, time
from pathlib import Path

trace_dir = Path(os.environ["TRACE_DIR"])
events_file = trace_dir / "events.jsonl"
par_state_file = trace_dir / "parallel_state.json"
par_lock_file = trace_dir / "parallel.lock"
ser_lock_file = trace_dir / "serial.lock"
args = sys.argv[1:]

def append_event(ev):
    with open(events_file, "a", encoding="utf-8") as h:
        fcntl.flock(h.fileno(), fcntl.LOCK_EX)
        h.write(json.dumps(ev) + "\\n")
        h.flush()
        fcntl.flock(h.fileno(), fcntl.LOCK_UN)

def update_par(delta):
    with open(par_lock_file, "a+", encoding="utf-8") as lf:
        fcntl.flock(lf.fileno(), fcntl.LOCK_EX)
        if par_state_file.exists():
            state = json.loads(par_state_file.read_text(encoding="utf-8"))
        else:
            state = {"active": 0, "max_active": 0}
        state["active"] += delta
        if state["active"] > state["max_active"]:
            state["max_active"] = state["active"]
        par_state_file.write_text(json.dumps(state), encoding="utf-8")
        res = dict(state)
        fcntl.flock(lf.fileno(), fcntl.LOCK_UN)
        return res

start_ns = time.monotonic_ns()
if "--no-run" in args:
    time.sleep(0.08)
    end_ns = time.monotonic_ns()
    append_event({"kind": "compile_no_run", "args": args, "start_ns": start_ns, "end_ns": end_ns})
    sys.exit(0)
if args and args[0] == "check":
    end_ns = time.monotonic_ns()
    append_event({"kind": "check", "args": args, "start_ns": start_ns, "end_ns": end_ns})
    sys.exit(0)

pkg = args[args.index("-p") + 1] if "-p" in args else "unknown"
if pkg.startswith("dgraph_"):
    # Non-blocking exclusive lock proves zero overlap among serial_exclusive gates.
    with open(ser_lock_file, "a+", encoding="utf-8") as sf:
        try:
            fcntl.flock(sf.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            print(f"OVERLAP DETECTED in serial_exclusive for {pkg}", file=sys.stderr)
            sys.exit(99)
        try:
            time.sleep(0.12)
            end_ns = time.monotonic_ns()
            append_event({"kind": "serial_test", "pkg": pkg, "args": args, "start_ns": start_ns, "end_ns": end_ns})
        finally:
            fcntl.flock(sf.fileno(), fcntl.LOCK_UN)
    print(f"test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out")
    sys.exit(0)

# Isolated gate: synchronize with a short barrier so parallel runs deterministically overlap.
update_par(+1)
try:
    deadline = time.monotonic() + 0.45
    while time.monotonic() < deadline:
        st = json.loads(par_state_file.read_text(encoding="utf-8"))
        if st["max_active"] >= 2:
            time.sleep(0.08)
            break
        time.sleep(0.01)
    end_ns = time.monotonic_ns()
    append_event({"kind": "parallel_test", "pkg": pkg, "args": args, "start_ns": start_ns, "end_ns": end_ns})
finally:
    update_par(-1)

print(f"test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out")
"""

            compose_script = (
                "#!/usr/bin/env bash\n"
                f"{sys.executable} - <<'PY'\n"
                "import fcntl, json, os, sys, time\n"
                "from pathlib import Path\n"
                "td = Path(os.environ['TRACE_DIR'])\n"
                "start_ns = time.monotonic_ns()\n"
                "with open(td / 'serial.lock', 'a+', encoding='utf-8') as sf:\n"
                "    fcntl.flock(sf.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)\n"
                "    try:\n"
                "        time.sleep(0.10)\n"
                "        end_ns = time.monotonic_ns()\n"
                "        with open(td / 'events.jsonl', 'a', encoding='utf-8') as ef:\n"
                "            fcntl.flock(ef.fileno(), fcntl.LOCK_EX)\n"
                "            ef.write(json.dumps({'kind': 'serial_compose', 'pkg': 'compose-smoke', 'start_ns': start_ns, 'end_ns': end_ns}) + '\\n')\n"
                "            fcntl.flock(ef.fileno(), fcntl.LOCK_UN)\n"
                "    finally:\n"
                "        fcntl.flock(sf.fileno(), fcntl.LOCK_UN)\n"
                "PY\n"
            )

            bin_dir, trace_dir = _make_executor_repo(
                root,
                plan,
                cargo_py,
                extra_files={"scripts/compose-smoke.sh": compose_script},
            )

            proc = _run_affected_sh(
                root,
                bin_dir,
                trace_dir,
                extra_env={"HODEI_AFFECTED_JOBS": "2"},
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)

            events = _read_trace_events(trace_dir)
            compile_events = [e for e in events if e["kind"] == "compile_no_run"]
            check_events = [e for e in events if e["kind"] == "check"]
            parallel_events = [e for e in events if e["kind"] == "parallel_test"]
            serial_events = [e for e in events if e["kind"] in ("serial_test", "serial_compose")]

            # 1) Compile-once: exactly one grouped `--no-run` and zero per-gate `cargo check`.
            self.assertEqual(len(compile_events), 1, events)
            self.assertEqual(len(check_events), 0, events)
            self.assertEqual(len(parallel_events), 4, events)
            self.assertEqual(len(serial_events), 3, events)

            # 2) Compile finished strictly before any test started.
            compile_end = compile_events[0]["end_ns"]
            for ev in parallel_events + serial_events:
                self.assertGreaterEqual(ev["start_ns"], compile_end)

            # 3) parallel_isolated ran concurrently with bounded jobs (1 < max_active <= 2).
            par_state = json.loads((trace_dir / "parallel_state.json").read_text(encoding="utf-8"))
            self.assertEqual(par_state["active"], 0)
            self.assertGreaterEqual(
                par_state["max_active"],
                2,
                f"parallel_isolated must overlap concurrently; got {par_state}",
            )
            self.assertLessEqual(
                par_state["max_active"],
                2,
                f"HODEI_AFFECTED_JOBS=2 must bound concurrency; got {par_state}",
            )
            has_overlap = any(
                a["start_ns"] < b["end_ns"] and b["start_ns"] < a["end_ns"]
                for i, a in enumerate(parallel_events)
                for b in parallel_events[i + 1 :]
            )
            self.assertTrue(has_overlap, f"expected temporal overlap in parallel_isolated: {parallel_events}")

            # 4) serial_exclusive started after parallel_isolated and had zero overlap.
            max_parallel_end = max(e["end_ns"] for e in parallel_events)
            serial_sorted = sorted(serial_events, key=lambda e: e["start_ns"])
            self.assertGreaterEqual(serial_sorted[0]["start_ns"], max_parallel_end)
            for prev, nxt in zip(serial_sorted, serial_sorted[1:]):
                self.assertLessEqual(
                    prev["end_ns"],
                    nxt["start_ns"],
                    f"serial_exclusive gates overlapped: {prev} vs {nxt}",
                )

            # 5) Exclusive cargo test gates received --test-threads=1.
            for ev in serial_events:
                if ev["kind"] == "serial_test":
                    self.assertIn("--test-threads=1", ev["args"], ev)

            # 6) Report and cost history recorded compile_plan once + all 7 gates cleanly.
            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            self.assertEqual(report["result"], "PASS")
            self.assertEqual(len(report["compile_plan"]), 1)
            self.assertEqual(report["compile_plan"][0]["status"], "PASS")
            self.assertEqual(len(report["gates"]), 7)
            for gate in report["gates"]:
                self.assertEqual(gate["status"], "PASS", gate)
                self.assertEqual([p["phase"] for p in gate["phases"]], ["execution"], gate)

            run_files = list((root / "target" / "reports" / "runs").glob("*.json"))
            self.assertEqual(len(run_files), 1)
            run = json.loads(run_files[0].read_text(encoding="utf-8"))
            compile_phases = [p for p in run["phases"] if p["name"] == "compile"]
            exec_phases = [p for p in run["phases"] if p["name"] == "execution"]
            self.assertEqual(len(compile_phases), 1)
            self.assertEqual(compile_phases[0]["stage"], "compile_plan:default-profile")
            self.assertEqual(len(exec_phases), 7)
            self.assertEqual(run["gate_counts"], {"PASSED": 7, "FAILED": 0, "NOT_RUN": 0})
            self.assertEqual(run["test_counts"]["PASSED"], 16)

    def test_compile_plan_failure_fails_closed_without_running_dependent_tests(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = {
                "affected_crates": [{"name": "alpha"}, {"name": "beta"}],
                "gates": [
                    {
                        "gate": "test:alpha",
                        "kind": "test",
                        "package": "alpha",
                        "command": "cargo test -p alpha",
                        "reason": "alpha changed",
                        "compile_group": "default-profile",
                        "isolation": "isolated",
                        "parallelizable": True,
                        "shared_resources": [],
                        "test_threads": None,
                    },
                    {
                        "gate": "test:beta",
                        "kind": "test",
                        "package": "beta",
                        "command": "cargo test -p beta",
                        "reason": "beta changed",
                        "compile_group": "default-profile",
                        "isolation": "isolated",
                        "parallelizable": True,
                        "shared_resources": [],
                        "test_threads": None,
                    },
                ],
                "compile_plan": [
                    {
                        "group": "default-profile",
                        "features": "default",
                        "profile": "test",
                        "command": "cargo test --no-run -p alpha -p beta",
                        "gates": ["test:alpha", "test:beta"],
                    }
                ],
                "lanes": {
                    "parallel_isolated": ["test:alpha", "test:beta"],
                    "serial_exclusive": [],
                },
            }

            cargo_py = """
import json, os, sys
from pathlib import Path
events_file = Path(os.environ["TRACE_DIR"]) / "events.jsonl"
args = sys.argv[1:]
with open(events_file, "a", encoding="utf-8") as h:
    h.write(json.dumps({"args": args}) + "\\n")
if "--no-run" in args:
    print("error[E0425]: cannot find value `broken` in this scope", file=sys.stderr)
    sys.exit(101)
print("test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out")
"""
            bin_dir, trace_dir = _make_executor_repo(root, plan, cargo_py)
            proc = _run_affected_sh(root, bin_dir, trace_dir)

            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            events = _read_trace_events(trace_dir)
            # Only compile_plan ran; neither dependent test gate was executed.
            self.assertEqual(len(events), 1, events)
            self.assertIn("--no-run", events[0]["args"])

            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            self.assertEqual(report["result"], "FAIL")
            self.assertEqual(report["compile_plan"][0]["status"], "FAIL")
            for gate in report["gates"]:
                self.assertEqual(gate["status"], "FAIL", gate)
                self.assertEqual(gate["exit_code"], 101, gate)
                self.assertEqual(gate["phases"][0]["status"], "NOT_RUN", gate)

            run = json.loads(next((root / "target" / "reports" / "runs").glob("*.json")).read_text(encoding="utf-8"))
            self.assertEqual(run["gate_counts"], {"PASSED": 0, "FAILED": 2, "NOT_RUN": 0})
            self.assertTrue(any(p["name"] == "compile" and p["status"] == "FAILED" for p in run["phases"]))
            self.assertTrue(run["failures"])

    def test_parallel_gate_failure_propagates_fail_closed(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = {
                "affected_crates": [{"name": "ok_pkg"}, {"name": "bad_pkg"}],
                "gates": [
                    {
                        "gate": "test:ok_pkg",
                        "kind": "test",
                        "package": "ok_pkg",
                        "command": "cargo test -p ok_pkg",
                        "reason": "ok_pkg changed",
                        "compile_group": "default-profile",
                        "isolation": "isolated",
                        "parallelizable": True,
                        "shared_resources": [],
                        "test_threads": None,
                    },
                    {
                        "gate": "test:bad_pkg",
                        "kind": "test",
                        "package": "bad_pkg",
                        "command": "cargo test -p bad_pkg",
                        "reason": "bad_pkg changed",
                        "compile_group": "default-profile",
                        "isolation": "isolated",
                        "parallelizable": True,
                        "shared_resources": [],
                        "test_threads": None,
                    },
                ],
                "compile_plan": [
                    {
                        "group": "default-profile",
                        "features": "default",
                        "profile": "test",
                        "command": "cargo test --no-run -p bad_pkg -p ok_pkg",
                        "gates": ["test:ok_pkg", "test:bad_pkg"],
                    }
                ],
                "lanes": {
                    "parallel_isolated": ["test:ok_pkg", "test:bad_pkg"],
                    "serial_exclusive": [],
                },
            }

            cargo_py = """
import sys
args = sys.argv[1:]
if "--no-run" in args:
    sys.exit(0)
pkg = args[args.index("-p") + 1]
if pkg == "bad_pkg":
    print("test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out")
    sys.exit(101)
print("test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out")
"""
            bin_dir, trace_dir = _make_executor_repo(root, plan, cargo_py)
            proc = _run_affected_sh(root, bin_dir, trace_dir, extra_env={"HODEI_AFFECTED_JOBS": "2"})

            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            self.assertEqual(report["result"], "FAIL")
            by_gate = {g["gate"]: g["status"] for g in report["gates"]}
            self.assertEqual(by_gate, {"test:ok_pkg": "PASS", "test:bad_pkg": "FAIL"})

    def test_skips_exit_77_and_ignored_only_tests_are_recorded_as_not_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = {
                "affected_crates": [{"name": "ignored_pkg"}],
                "gates": [
                    {
                        "gate": "test:ignored_pkg",
                        "kind": "test",
                        "package": "ignored_pkg",
                        "command": "cargo test -p ignored_pkg",
                        "reason": "ignored_pkg changed",
                        "compile_group": "default-profile",
                        "isolation": "isolated",
                        "parallelizable": True,
                        "shared_resources": [],
                        "test_threads": None,
                    },
                    {
                        "gate": "compose-smoke",
                        "kind": "compose",
                        "package": None,
                        "command": "bash scripts/compose-smoke.sh",
                        "reason": "compose changed",
                        "compile_group": None,
                        "isolation": "exclusive",
                        "parallelizable": False,
                        "shared_resources": ["podman", "ports"],
                        "test_threads": 1,
                    },
                ],
                "compile_plan": [
                    {
                        "group": "default-profile",
                        "features": "default",
                        "profile": "test",
                        "command": "cargo test --no-run -p ignored_pkg",
                        "gates": ["test:ignored_pkg"],
                    }
                ],
                "lanes": {
                    "parallel_isolated": ["test:ignored_pkg"],
                    "serial_exclusive": ["compose-smoke"],
                },
            }

            cargo_py = """
import sys
args = sys.argv[1:]
if "--no-run" in args:
    sys.exit(0)
print("test result: ok. 0 passed; 0 failed; 3 ignored; 0 measured; 0 filtered out")
"""
            compose_skip = "#!/usr/bin/env bash\necho 'NOT_RUN: podman missing'\nexit 77\n"
            bin_dir, trace_dir = _make_executor_repo(
                root,
                plan,
                cargo_py,
                extra_files={"scripts/compose-smoke.sh": compose_skip},
            )
            proc = _run_affected_sh(root, bin_dir, trace_dir)

            # Fail-closed: NOT_RUN must exit 1, never 0.
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            self.assertEqual(report["result"], "NOT_RUN")
            by_gate = {g["gate"]: g for g in report["gates"]}
            self.assertEqual(by_gate["test:ignored_pkg"]["status"], "NOT_RUN")
            self.assertEqual(by_gate["test:ignored_pkg"]["phases"][0]["status"], "NOT_RUN")
            self.assertEqual(by_gate["compose-smoke"]["status"], "NOT_RUN")
            self.assertEqual(by_gate["compose-smoke"]["phases"][0]["status"], "NOT_RUN")

            run = json.loads(next((root / "target" / "reports" / "runs").glob("*.json")).read_text(encoding="utf-8"))
            self.assertEqual(run["gate_counts"], {"PASSED": 0, "FAILED": 0, "NOT_RUN": 2})
            self.assertEqual(run["test_counts"]["PASSED"], 0)
            self.assertGreaterEqual(run["test_counts"]["NOT_RUN"], 3)
            self.assertEqual(run["phase_summary"]["not_run_phases"], 2)

    def test_non_test_gates_respect_lanes_prerequisites_and_invalid_jobs_fails_closed(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = {
                "affected_crates": [{"name": "alpha"}],
                "gates": [
                    {
                        "gate": "fmt:alpha",
                        "kind": "fmt",
                        "package": "alpha",
                        "command": "cargo fmt -p alpha -- --check",
                        "reason": "alpha changed",
                        "compile_group": None,
                        "isolation": "isolated",
                        "parallelizable": True,
                        "shared_resources": [],
                        "test_threads": None,
                    },
                    {
                        "gate": "clippy:alpha",
                        "kind": "clippy",
                        "package": "alpha",
                        "command": "cargo clippy -p alpha --all-targets -- -D warnings",
                        "reason": "alpha changed",
                        "compile_group": None,
                        "isolation": "isolated",
                        "parallelizable": True,
                        "shared_resources": [],
                        "test_threads": None,
                    },
                    {
                        "gate": "openapi",
                        "kind": "openapi",
                        "package": None,
                        "command": "bash scripts/check-openapi.sh",
                        "reason": "openapi changed",
                        "compile_group": None,
                        "isolation": "isolated",
                        "parallelizable": True,
                        "shared_resources": [],
                        "test_threads": None,
                    },
                    {
                        "gate": "helm-chart",
                        "kind": "helm",
                        "package": None,
                        "command": "bash scripts/test-helm-chart.sh",
                        "reason": "chart changed",
                        "compile_group": None,
                        "isolation": "exclusive",
                        "parallelizable": False,
                        "shared_resources": ["helm", "ports"],
                        "test_threads": 1,
                    },
                ],
                "compile_plan": [],
                "lanes": {
                    "parallel_isolated": ["fmt:alpha", "clippy:alpha", "openapi"],
                    "serial_exclusive": ["helm-chart"],
                },
            }

            cargo_py = """
import json, os, sys
from pathlib import Path
events_file = Path(os.environ["TRACE_DIR"]) / "events.jsonl"
with open(events_file, "a", encoding="utf-8") as h:
    h.write(json.dumps({"args": sys.argv[1:]}) + "\\n")
"""
            bin_dir, trace_dir = _make_executor_repo(
                root,
                plan,
                cargo_py,
                extra_files={
                    "scripts/check-openapi.sh": "#!/usr/bin/env bash\nexit 0\n",
                    # scripts/test-helm-chart.sh intentionally omitted to verify NOT_RUN prerequisite
                },
            )

            bad_jobs = _run_affected_sh(root, bin_dir, trace_dir, extra_env={"HODEI_AFFECTED_JOBS": "0"})
            self.assertEqual(bad_jobs.returncode, 2)
            self.assertIn("HODEI_AFFECTED_JOBS", bad_jobs.stderr)

            proc = _run_affected_sh(root, bin_dir, trace_dir, extra_env={"HODEI_AFFECTED_JOBS": "2"})
            # helm-chart missing prerequisite -> NOT_RUN -> overall exit 1 (never PASS).
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            self.assertEqual(report["result"], "NOT_RUN")
            by_gate = {g["gate"]: g["status"] for g in report["gates"]}
            self.assertEqual(
                by_gate,
                {
                    "fmt:alpha": "PASS",
                    "clippy:alpha": "PASS",
                    "openapi": "PASS",
                    "helm-chart": "NOT_RUN",
                },
            )


class BudgetCancellationTests(unittest.TestCase):
    """HSP-392 AC3: budget exhaustion stops only own process trees, keeps
    the evidence, and offers a selectable re-evaluation; --only-gates runs
    exactly its selection and declares the rest NOT_RUN."""

    @staticmethod
    def _budget_plan() -> dict:
        return {
            "affected_crates": [
                {"name": "quick"},
                {"name": "slow"},
                {"name": "extra"},
            ],
            "gates": [
                {
                    "gate": "test:quick",
                    "kind": "test",
                    "package": "quick",
                    "command": "cargo test -p quick",
                    "reason": "quick changed",
                    "compile_group": "default-profile",
                    "isolation": "isolated",
                    "parallelizable": True,
                    "shared_resources": [],
                    "test_threads": None,
                },
                {
                    "gate": "test:slow",
                    "kind": "test",
                    "package": "slow",
                    "command": "cargo test -p slow",
                    "reason": "slow changed",
                    "compile_group": "default-profile",
                    "isolation": "exclusive",
                    "parallelizable": False,
                    "shared_resources": [],
                    "test_threads": 1,
                },
                {
                    "gate": "test:extra",
                    "kind": "test",
                    "package": "extra",
                    "command": "cargo test -p extra",
                    "reason": "extra changed",
                    "compile_group": "default-profile",
                    "isolation": "exclusive",
                    "parallelizable": False,
                    "shared_resources": [],
                    "test_threads": 1,
                },
            ],
            "compile_plan": [
                {
                    "group": "default-profile",
                    "features": "default",
                    "profile": "test",
                    "command": "cargo test --no-run -p quick -p slow -p extra",
                    "gates": ["test:quick", "test:slow", "test:extra"],
                }
            ],
            "lanes": {
                "parallel_isolated": ["test:quick"],
                "serial_exclusive": ["test:slow", "test:extra"],
            },
        }

    @staticmethod
    def _sleeper_cargo_body() -> str:
        return (
            "import json, os, sys, time\n"
            "from pathlib import Path\n"
            "trace = Path(os.environ['TRACE_DIR']) / 'events.jsonl'\n"
            "args = sys.argv[1:]\n"
            "if '--no-run' in args:\n"
            "    trace.parent.mkdir(parents=True, exist_ok=True)\n"
            "    with open(trace, 'a', encoding='utf-8') as h:\n"
            "        h.write(json.dumps({'kind': 'compile_no_run'}) + '\\n')\n"
            "    sys.exit(0)\n"
            "pkg = args[args.index('-p') + 1] if '-p' in args else 'unknown'\n"
            "with open(trace, 'a', encoding='utf-8') as h:\n"
            "    h.write(json.dumps({'kind': 'run', 'pkg': pkg}) + '\\n')\n"
            "if pkg == 'slow':\n"
            "    time.sleep(45)\n"
            "sys.exit(0)\n"
        )

    _PASS_THROUGH_CARGO = (
        "import json, os, sys\n"
        "from pathlib import Path\n"
        "trace = Path(os.environ['TRACE_DIR']) / 'events.jsonl'\n"
        "args = sys.argv[1:]\n"
        "if '--no-run' in args: sys.exit(0)\n"
        "pkg = args[args.index('-p') + 1] if '-p' in args else 'unknown'\n"
        "with open(trace, 'a', encoding='utf-8') as h:\n"
        "    h.write(json.dumps({'kind': 'run', 'pkg': pkg}) + '\\n')\n"
        "sys.exit(0)\n"
    )

    def _start_unrelated_sleeper(self):
        # A process of nobody else's business: own session, never
        # registered by the script under test. Cancellation must leave it
        # alone.
        proc = subprocess.Popen(
            ["sleep", "120"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        self.addCleanup(lambda: (proc.poll() is None and proc.kill(), proc.wait()))
        return proc

    def test_budget_expiry_cancels_only_own_tree_and_never_reports_pass(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = self._budget_plan()
            bin_dir, trace_dir = _make_executor_repo(root, plan, self._sleeper_cargo_body())
            unrelated = self._start_unrelated_sleeper()

            started = time.monotonic()
            proc = _run_affected_sh(
                root, bin_dir, trace_dir, extra_args=["--budget-seconds", "2"]
            )
            elapsed = time.monotonic() - started

            # The budget, not the 45 s sleeper, bounds the run.
            self.assertLess(
                elapsed, 30, f"the run took {elapsed:.1f}s: the budget did not stop the slow gate"
            )

            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            statuses = {g["gate"]: g["status"] for g in report["gates"]}
            notes = {g["gate"]: g.get("note", "") for g in report["gates"]}

            # The gate that finished before the deadline keeps its PASS.
            self.assertEqual(statuses["test:quick"], "PASS", notes["test:quick"])
            # The cancelled gate is NOT_RUN with the reason spelled out:
            # a cancellation is not a failure and never a pass.
            self.assertEqual(statuses["test:slow"], "NOT_RUN", notes["test:slow"])
            self.assertIn("presupuesto", notes["test:slow"], notes["test:slow"])
            # A gate that never got its turn is NOT_RUN with the budget
            # reason too: nothing is silently dropped from the plan.
            self.assertEqual(statuses["test:extra"], "NOT_RUN", notes["test:extra"])
            self.assertIn("presupuesto", notes["test:extra"], notes["test:extra"])

            # The report says NOT_RUN and the script refuses to call it green.
            self.assertEqual(report["result"], "NOT_RUN")
            self.assertNotEqual(proc.returncode, 0)

            # Candidate and evidence survive the cancellation: plan,
            # results, phases, logs and report are all on disk, inside the
            # run's own directory (HSP-397: per-run isolation).
            evidence = _only_report(root).parent
            for artifact in ["plan.json", "results.tsv", "phases.tsv", "report.json"]:
                self.assertTrue((evidence / artifact).exists(), f"missing {artifact}")
            self.assertTrue(
                any((evidence / "logs").glob("test_slow.log")),
                "the cancelled gate keeps its log",
            )

            # The proposal of a selectable re-evaluation names the
            # cancelled gates and how to run exactly them.
            self.assertIn("--only-gates", proc.stdout)
            self.assertIn("test:slow", proc.stdout)
            self.assertIn("test:extra", proc.stdout)

            # Fencing: only this script's process trees were stopped. The
            # unrelated sleeper is still alive...
            self.assertIsNone(unrelated.poll(), "the unrelated process was killed by the budget")
            # ...and nothing of the cancelled gate survives.
            leftover = subprocess.run(
                ["pgrep", "-f", f"{root}/bin/cargo test -p slow"], capture_output=True, text=True
            )
            self.assertEqual(leftover.stdout.strip(), "", "processes of the cancelled gate survived")

    def test_only_gates_runs_the_selection_and_declares_the_rest(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = self._budget_plan()
            # Nothing sleeps here: the selection semantics are the subject.
            bin_dir, trace_dir = _make_executor_repo(root, plan, self._PASS_THROUGH_CARGO)
            proc = _run_affected_sh(
                root, bin_dir, trace_dir, extra_args=["--only-gates", "test:slow"]
            )

            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            statuses = {g["gate"]: g["status"] for g in report["gates"]}
            notes = {g["gate"]: g.get("note", "") for g in report["gates"]}

            self.assertEqual(statuses["test:slow"], "PASS", notes["test:slow"])
            self.assertEqual(statuses["test:quick"], "NOT_RUN")
            self.assertIn("--only-gates", notes["test:quick"])
            self.assertEqual(statuses["test:extra"], "NOT_RUN")
            self.assertIn("--only-gates", notes["test:extra"])
            # A partial re-evaluation is not a full green: NOT_RUN stays
            # NOT_RUN and the exit code says so.
            self.assertEqual(report["result"], "NOT_RUN")
            self.assertNotEqual(proc.returncode, 0)

            # The selection really ran only its gate.
            events = _read_trace_events(trace_dir)
            executed = [e["pkg"] for e in events if e.get("kind") == "run"]
            self.assertEqual(executed, ["slow"], f"selection ran {executed}")

    def test_only_gates_rejects_unknown_gate_names(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = self._budget_plan()
            bin_dir, trace_dir = _make_executor_repo(root, plan, "import sys\nsys.exit(0)\n")
            proc = _run_affected_sh(
                root, bin_dir, trace_dir, extra_args=["--only-gates", "no-such-gate"]
            )
            self.assertEqual(proc.returncode, 2)
            self.assertIn("no existe en el plan", proc.stderr)

    def test_without_budget_the_flow_is_unchanged_and_green(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = self._budget_plan()
            bin_dir, trace_dir = _make_executor_repo(root, plan, self._PASS_THROUGH_CARGO)
            proc = _run_affected_sh(root, bin_dir, trace_dir)
            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            statuses = {g["gate"]: g["status"] for g in report["gates"]}
            self.assertEqual(report["result"], "PASS", statuses)
            self.assertEqual(proc.returncode, 0)
            self.assertFalse((root / "target/test-affected/budget.expired").exists())

    def test_a_stale_expired_flag_does_not_poison_a_budgetless_run(self):
        # Found by the real-repo demonstration (HSP-392): a budget.expired
        # left behind by a previous run cancelled the next budget-less run,
        # because the flag was only cleaned inside the budget activation.
        # HSP-397 moves every flag into the run's own directory and sweeps
        # the leftovers of dead runs at startup: neither the old shared
        # flag location nor a stale run directory may poison this run.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = self._budget_plan()
            bin_dir, trace_dir = _make_executor_repo(root, plan, self._PASS_THROUGH_CARGO)
            stale = root / "target/test-affected"
            stale.mkdir(parents=True, exist_ok=True)
            (stale / "budget.expired").write_text("", encoding="utf-8")
            # A run directory owned by a process that no longer exists:
            # its pid comes from a finished child, so it is genuinely dead.
            departed = subprocess.Popen(["sleep", "0"])
            departed.wait()
            stale_run = stale / f"run.{departed.pid}"
            (stale_run / "logs").mkdir(parents=True, exist_ok=True)
            (stale_run / "budget.expired").write_text("", encoding="utf-8")

            proc = _run_affected_sh(root, bin_dir, trace_dir)

            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            statuses = {g["gate"]: g["status"] for g in report["gates"]}
            self.assertEqual(report["result"], "PASS", statuses)
            self.assertEqual(proc.returncode, 0)
            self.assertNotIn("presupuesto", proc.stdout)
            # The dead run's leftovers were swept; the live run's own
            # directory remains.
            self.assertFalse(stale_run.exists(), "stale run dir of a dead run survived")
            self.assertTrue(_only_report(root).parent.exists())

    @staticmethod
    def _parallel_budget_plan() -> dict:
        return {
            "affected_crates": [
                {"name": "quick"},
                {"name": "slowpar"},
            ],
            "gates": [
                {
                    "gate": "test:quick",
                    "kind": "test",
                    "package": "quick",
                    "command": "cargo test -p quick",
                    "reason": "quick changed",
                    "compile_group": "default-profile",
                    "isolation": "isolated",
                    "parallelizable": True,
                    "shared_resources": [],
                    "test_threads": None,
                },
                {
                    "gate": "test:slowpar",
                    "kind": "test",
                    "package": "slowpar",
                    "command": "cargo test -p slowpar",
                    "reason": "slowpar changed",
                    "compile_group": "default-profile",
                    "isolation": "isolated",
                    "parallelizable": True,
                    "shared_resources": [],
                    "test_threads": None,
                },
            ],
            "compile_plan": [
                {
                    "group": "default-profile",
                    "features": "default",
                    "profile": "test",
                    "command": "cargo test --no-run -p quick -p slowpar",
                    "gates": ["test:quick", "test:slowpar"],
                }
            ],
            "lanes": {
                "parallel_isolated": ["test:quick", "test:slowpar"],
                "serial_exclusive": [],
            },
        }

    @staticmethod
    def _parallel_sleeper_cargo_body() -> str:
        return (
            "import json, os, sys, time\n"
            "from pathlib import Path\n"
            "trace = Path(os.environ['TRACE_DIR']) / 'events.jsonl'\n"
            "args = sys.argv[1:]\n"
            "if '--no-run' in args:\n"
            "    trace.parent.mkdir(parents=True, exist_ok=True)\n"
            "    with open(trace, 'a', encoding='utf-8') as h:\n"
            "        h.write(json.dumps({'kind': 'compile_no_run'}) + '\\n')\n"
            "    sys.exit(0)\n"
            "pkg = args[args.index('-p') + 1] if '-p' in args else 'unknown'\n"
            "with open(trace, 'a', encoding='utf-8') as h:\n"
            "    h.write(json.dumps({'kind': 'run', 'pkg': pkg}) + '\\n')\n"
            "if pkg == 'slowpar':\n"
            "    time.sleep(45)\n"
            "sys.exit(0)\n"
        )

    def test_budget_cancels_a_slow_parallel_gate_midrun(self):
        # F1 of the correction round: the worker subshell of the
        # parallel_isolated lane is the process-group leader (the main
        # shell's `set -m` assigns it one), the step inside it is NOT — so
        # the fence must sweep the WORKER's group. A 45 s sleeper as a
        # parallel gate must die by the budget, not run to its natural end.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = self._parallel_budget_plan()
            bin_dir, trace_dir = _make_executor_repo(
                root, plan, self._parallel_sleeper_cargo_body()
            )
            unrelated = self._start_unrelated_sleeper()

            started = time.monotonic()
            proc = _run_affected_sh(
                root, bin_dir, trace_dir, extra_args=["--budget-seconds", "2"]
            )
            elapsed = time.monotonic() - started

            # The budget, not the 45 s sleeper, bounds the run.
            self.assertLess(
                elapsed,
                30,
                f"the parallel lane took {elapsed:.1f}s: the budget did not stop the slow gate",
            )

            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            statuses = {g["gate"]: g["status"] for g in report["gates"]}
            notes = {g["gate"]: g.get("note", "") for g in report["gates"]}

            # The gate that finished before the deadline keeps its PASS.
            self.assertEqual(statuses["test:quick"], "PASS", notes["test:quick"])
            # The cancelled parallel gate is NOT_RUN with the reason spelled
            # out: a cancellation is not a failure and never a pass.
            self.assertEqual(statuses["test:slowpar"], "NOT_RUN", notes["test:slowpar"])
            self.assertIn("presupuesto", notes["test:slowpar"], notes["test:slowpar"])

            self.assertEqual(report["result"], "NOT_RUN")
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("--only-gates", proc.stdout)
            self.assertIn("test:slowpar", proc.stdout)

            # Fencing: the unrelated sleeper is still alive...
            self.assertIsNone(unrelated.poll(), "the unrelated process was killed by the budget")
            # ...and nothing of the cancelled parallel gate survives.
            leftover = subprocess.run(
                ["pgrep", "-f", f"{root}/bin/cargo test -p slowpar"], capture_output=True, text=True
            )
            self.assertEqual(leftover.stdout.strip(), "", "parallel-gate processes survived")

    def test_budget_proposal_ignores_gates_excluded_by_selection(self):
        # F3 of the correction round: the budget proposal must name the
        # gates the BUDGET left pending, not the gates a --only-gates
        # selection excluded on purpose.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = self._budget_plan()
            # The sleeper body sleeps for package `slow`: selected here, so
            # the budget really cancels something and the proposal fires.
            bin_dir, trace_dir = _make_executor_repo(root, plan, self._sleeper_cargo_body())
            proc = _run_affected_sh(
                root,
                bin_dir,
                trace_dir,
                extra_args=["--budget-seconds", "2", "--only-gates", "test:quick,test:slow"],
            )

            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            statuses = {g["gate"]: g["status"] for g in report["gates"]}
            notes = {g["gate"]: g.get("note", "") for g in report["gates"]}
            self.assertEqual(statuses["test:quick"], "PASS", notes["test:quick"])
            self.assertEqual(statuses["test:slow"], "NOT_RUN", notes["test:slow"])
            self.assertIn("presupuesto", notes["test:slow"], notes["test:slow"])
            self.assertEqual(statuses["test:extra"], "NOT_RUN")
            self.assertIn("fuera de la seleccion", notes["test:extra"])
            self.assertEqual(report["result"], "NOT_RUN")
            self.assertEqual(proc.returncode, 1)

            # The proposal names the budget-pending gate and not the
            # selection-excluded one (nor the gate that passed).
            marker = "── presupuesto agotado ──"
            self.assertIn(marker, proc.stdout)
            proposal = proc.stdout.split(marker, 1)[1]
            self.assertIn("test:slow", proposal)
            self.assertNotIn("test:extra", proposal)
            self.assertNotIn("test:quick", proposal)


class ConcurrentRunIsolationTests(unittest.TestCase):
    """HSP-397 F12: two concurrent runs of the executor in the SAME checkout
    must each keep their own plan, schedule, logs and results, intact.

    In 305dd66 PLAN_DIR is fixed per checkout and every run starts by
    rm -rf'ing schedule/, results.d/, phases.d/, output.d/ and the logs:
    the second run erases the first one's state while it is still running,
    and the shared report.json is whoever writes last.
    """

    @staticmethod
    def _two_gate_plan() -> dict:
        return {
            "affected_crates": [{"name": "slow"}, {"name": "fast"}],
            "gates": [
                {
                    "gate": "test:slow",
                    "kind": "test",
                    "package": "slow",
                    "command": "cargo test -p slow",
                    "reason": "slow changed",
                    "compile_group": "default-profile",
                    "isolation": "isolated",
                    "parallelizable": True,
                    "shared_resources": [],
                    "test_threads": None,
                },
                {
                    "gate": "test:fast",
                    "kind": "test",
                    "package": "fast",
                    "command": "cargo test -p fast",
                    "reason": "fast changed",
                    "compile_group": "default-profile",
                    "isolation": "isolated",
                    "parallelizable": True,
                    "shared_resources": [],
                    "test_threads": None,
                },
            ],
            "compile_plan": [
                {
                    "group": "default-profile",
                    "features": "default",
                    "profile": "test",
                    "command": "cargo test --no-run -p slow -p fast",
                    "gates": ["test:slow", "test:fast"],
                }
            ],
            "lanes": {
                "parallel_isolated": ["test:slow", "test:fast"],
                "serial_exclusive": [],
            },
        }

    @staticmethod
    def _marker_cargo_body() -> str:
        return (
            "import json, os, sys, time\n"
            "from pathlib import Path\n"
            "trace = Path(os.environ['TRACE_DIR']) / 'events.jsonl'\n"
            "trace.parent.mkdir(parents=True, exist_ok=True)\n"
            "args = sys.argv[1:]\n"
            "marker = os.environ.get('RUN_MARKER', 'NO_MARKER')\n"
            "if '--no-run' in args:\n"
            "    with open(trace, 'a', encoding='utf-8') as h:\n"
            "        h.write(json.dumps({'kind': 'compile_no_run', 'marker': marker}) + '\\n')\n"
            "    sys.exit(0)\n"
            "pkg = args[args.index('-p') + 1] if '-p' in args else 'unknown'\n"
            "with open(trace, 'a', encoding='utf-8') as h:\n"
            "    h.write(json.dumps({'kind': 'run', 'pkg': pkg, 'marker': marker}) + '\\n')\n"
            "print(marker, flush=True)\n"
            "if pkg == 'slow':\n"
            "    time.sleep(6)\n"
            "print('test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out')\n"
            "sys.exit(0)\n"
        )

    @staticmethod
    def _wait_for_event(trace_dir: Path, want: dict, timeout: float = 30.0) -> bool:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            for event in _read_trace_events(trace_dir):
                if all(event.get(key) == value for key, value in want.items()):
                    return True
            time.sleep(0.05)
        return False

    def test_two_concurrent_runs_each_keep_their_own_intact_state(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir, _ = _make_executor_repo(root, self._two_gate_plan(), self._marker_cargo_body())
            trace_a = root / "trace-a"
            trace_b = root / "trace-b"
            trace_a.mkdir()
            trace_b.mkdir()

            run_a = _start_affected_sh(
                root, bin_dir, trace_a, extra_env={"RUN_MARKER": "RUN_MARKER_A"}
            )
            self.assertTrue(
                self._wait_for_event(trace_a, {"kind": "run", "pkg": "slow", "marker": "RUN_MARKER_A"}),
                "run A never reached its slow gate",
            )
            # Run B starts while run A is mid-gate: at 305dd66 B's startup
            # rm -rf deletes A's schedule/results/logs underneath it.
            run_b = _start_affected_sh(
                root, bin_dir, trace_b, extra_env={"RUN_MARKER": "RUN_MARKER_B"}
            )
            rc_a = run_a.wait(timeout=90)
            rc_b = run_b.wait(timeout=90)
            out_a = run_a.stdout.read()
            err_a = run_a.stderr.read()
            out_b = run_b.stdout.read()
            err_b = run_b.stderr.read()

            # Each run exits green on its own.
            self.assertEqual(rc_a, 0, f"run A failed: {out_a}\n{err_a}")
            self.assertEqual(rc_b, 0, f"run B failed: {out_b}\n{err_b}")

            # Each run keeps its own report: two reports, not one shared
            # file that whoever writes last gets to keep.
            reports = _read_run_reports(root)
            self.assertEqual(
                len(reports),
                2,
                f"expected one intact report per run, found {len(reports)}: {reports}",
            )
            for report_path in reports:
                report = json.loads(report_path.read_text(encoding="utf-8"))
                statuses = {g["gate"]: g["status"] for g in report["gates"]}
                self.assertEqual(report["result"], "PASS", f"{report_path}: {statuses}")
                self.assertEqual(statuses, {"test:slow": "PASS", "test:fast": "PASS"})

            # Each run keeps its own logs, with its own marker and nothing
            # from the other run mixed in.
            for log_name in ("test_slow.log", "test_fast.log"):
                logs = _read_log_files(root, log_name)
                self.assertEqual(len(logs), 2, f"expected one {log_name} per run, found {logs}")
                contents = [path.read_text(encoding="utf-8") for path in logs]
                has_a = [c for c in contents if "RUN_MARKER_A" in c]
                has_b = [c for c in contents if "RUN_MARKER_B" in c]
                self.assertEqual(len(has_a), 1, f"{log_name}: run A's log lost: {contents}")
                self.assertEqual(len(has_b), 1, f"{log_name}: run B's log lost: {contents}")
                self.assertNotIn(
                    "RUN_MARKER_B", has_a[0], f"{log_name}: B's output leaked into A's log"
                )
                self.assertNotIn(
                    "RUN_MARKER_A", has_b[0], f"{log_name}: A's output leaked into B's log"
                )


class WorkerSurvivesItsStepTests(unittest.TestCase):
    """HSP-397 F13: in the parallel lane the step shares the worker's process
    group, so the step's unregister_worker deletes the very registration that
    was still covering the live worker. A budget that expires AFTER the step
    finished therefore finds an empty workers dir and never reaches the
    worker, which is still finishing the gate (log scan, result writes).

    The post-step phase is stretched deterministically: the gate prints a
    large log and the executor scans it with awk AFTER the step exits, so
    the worker stays alive well past a budget of 3 s with no registration.
    """

    @staticmethod
    def _postwork_plan() -> dict:
        return {
            "affected_crates": [{"name": "postwork"}],
            "gates": [
                {
                    "gate": "test:postwork",
                    "kind": "test",
                    "package": "postwork",
                    "command": "cargo test -p postwork",
                    "reason": "postwork changed",
                    "compile_group": "default-profile",
                    "isolation": "isolated",
                    "parallelizable": True,
                    "shared_resources": [],
                    "test_threads": None,
                },
            ],
            "compile_plan": [
                {
                    "group": "default-profile",
                    "features": "default",
                    "profile": "test",
                    "command": "cargo test --no-run -p postwork",
                    "gates": ["test:postwork"],
                }
            ],
            "lanes": {
                "parallel_isolated": ["test:postwork"],
                "serial_exclusive": [],
            },
        }

    @staticmethod
    def _big_log_cargo_body() -> str:
        return (
            "import json, os, sys\n"
            "from pathlib import Path\n"
            "trace = Path(os.environ['TRACE_DIR']) / 'events.jsonl'\n"
            "trace.parent.mkdir(parents=True, exist_ok=True)\n"
            "args = sys.argv[1:]\n"
            "if '--no-run' in args:\n"
            "    with open(trace, 'a', encoding='utf-8') as h:\n"
            "        h.write(json.dumps({'kind': 'compile_no_run'}) + '\\n')\n"
            "    sys.exit(0)\n"
            "pkg = args[args.index('-p') + 1] if '-p' in args else 'unknown'\n"
            "with open(trace, 'a', encoding='utf-8') as h:\n"
            "    h.write(json.dumps({'kind': 'run', 'pkg': pkg}) + '\\n')\n"
            "# A big step log: the executor scans it with awk after the step\n"
            "# exits, and THAT is when the worker is alive with no registration.\n"
            "sys.stdout.write('gate output line for the post-step log scan\\n' * 5000000)\n"
            "sys.stdout.write('test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\\n')\n"
            "sys.exit(0)\n"
        )

    def _start_unrelated_sleeper(self):
        # A process of nobody else's business: own session, never registered
        # by the script under test. Cancellation must leave it alone.
        proc = subprocess.Popen(
            ["sleep", "120"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        self.addCleanup(lambda: (proc.poll() is None and proc.kill(), proc.wait()))
        return proc

    def test_budget_expiring_after_the_step_reaches_the_live_worker(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir, trace_dir = _make_executor_repo(
                root, self._postwork_plan(), self._big_log_cargo_body()
            )
            unrelated = self._start_unrelated_sleeper()

            started = time.monotonic()
            proc = _run_affected_sh(root, bin_dir, trace_dir, extra_args=["--budget-seconds", "3"])
            elapsed = time.monotonic() - started

            report = json.loads(
                _read_run_reports(root)[0].read_text(encoding="utf-8")
            )
            statuses = {g["gate"]: g["status"] for g in report["gates"]}
            notes = {g["gate"]: g.get("note", "") for g in report["gates"]}

            # The budget, not the log scan, bounds the run: cancellation
            # reaches the live worker even though its step already finished.
            # The WALL of the execution itself is what the budget bounds;
            # the report's wall_duration_ms excludes the afterwards staging
            # of the (large) logs into the cost history, which is not the
            # budget's business.
            self.assertLess(
                report["wall_duration_ms"],
                4500,
                f"wall {report['wall_duration_ms']} ms: the budget expired with the worker alive and did not stop it",
            )
            # Coarse sanity guard on the whole invocation.
            self.assertLess(elapsed, 15, f"the run took {elapsed:.1f}s")

            # A cancellation is not a failure and never a pass: the gate the
            # worker was finishing is NOT_RUN with the budget reason spelled out.
            self.assertEqual(report["result"], "NOT_RUN", statuses)
            self.assertEqual(statuses["test:postwork"], "NOT_RUN", notes["test:postwork"])
            self.assertIn("presupuesto", notes["test:postwork"], notes["test:postwork"])
            self.assertNotEqual(proc.returncode, 0, proc.stdout + proc.stderr)

            # Fencing: the unrelated sleeper is still alive...
            self.assertIsNone(unrelated.poll(), "the unrelated process was killed by the budget")
            # ...and nothing of the cancelled gate survives.
            leftover = subprocess.run(
                ["pgrep", "-f", f"{root}/bin/cargo test -p postwork"], capture_output=True, text=True
            )
            self.assertEqual(leftover.stdout.strip(), "", "postwork-gate processes survived")


class CancellationIdentityTests(unittest.TestCase):
    """HSP-397: before EVERY signal the executor re-verifies the identity of
    the registered group against the live process table (leader pid + ps
    lstart). A recycled pgid must never be signaled; a registration whose
    token matches still gets the signal."""

    @staticmethod
    def _single_slow_gate_plan() -> dict:
        return {
            "affected_crates": [{"name": "slowpar"}],
            "gates": [
                {
                    "gate": "test:slowpar",
                    "kind": "test",
                    "package": "slowpar",
                    "command": "cargo test -p slowpar",
                    "reason": "slowpar changed",
                    "compile_group": "default-profile",
                    "isolation": "isolated",
                    "parallelizable": True,
                    "shared_resources": [],
                    "test_threads": None,
                },
            ],
            "compile_plan": [
                {
                    "group": "default-profile",
                    "features": "default",
                    "profile": "test",
                    "command": "cargo test --no-run -p slowpar",
                    "gates": ["test:slowpar"],
                }
            ],
            "lanes": {
                "parallel_isolated": ["test:slowpar"],
                "serial_exclusive": [],
            },
        }

    @staticmethod
    def _sleeping_cargo_body() -> str:
        return (
            "import json, os, sys, time\n"
            "from pathlib import Path\n"
            "trace = Path(os.environ['TRACE_DIR']) / 'events.jsonl'\n"
            "trace.parent.mkdir(parents=True, exist_ok=True)\n"
            "args = sys.argv[1:]\n"
            "if '--no-run' in args:\n"
            "    with open(trace, 'a', encoding='utf-8') as h:\n"
            "        h.write(json.dumps({'kind': 'compile_no_run'}) + '\\n')\n"
            "    sys.exit(0)\n"
            "pkg = args[args.index('-p') + 1] if '-p' in args else 'unknown'\n"
            "with open(trace, 'a', encoding='utf-8') as h:\n"
            "    h.write(json.dumps({'kind': 'run', 'pkg': pkg}) + '\\n')\n"
            "time.sleep(45)\n"
            "sys.exit(0)\n"
        )

    def _start_sleeper(self, seconds: int = 120):
        proc = subprocess.Popen(
            ["sleep", str(seconds)],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        self.addCleanup(lambda: (proc.poll() is None and proc.kill(), proc.wait()))
        return proc

    @staticmethod
    def _sleeper_token(pid: int) -> str:
        """The lstart of the sleeper, normalized exactly like the executor
        does: LC_ALL=C, whitespace collapsed."""
        raw = subprocess.run(
            ["ps", "-o", "lstart=", "-p", str(pid)],
            capture_output=True,
            text=True,
            env={"LC_ALL": "C", "PATH": os.environ["PATH"]},
        ).stdout
        return " ".join(raw.split())

    def _wait_for_workers_dir(self, root: Path, timeout: float = 30.0) -> Path | None:
        deadline = time.monotonic() + timeout
        base = root / "target" / "test-affected"
        while time.monotonic() < deadline:
            for run_dir in sorted(base.glob("run.*")):
                workers = run_dir / "workers.d"
                if workers.is_dir():
                    return workers
            time.sleep(0.05)
        return None

    @staticmethod
    def _wait_gone(proc: subprocess.Popen, timeout: float = 10.0) -> bool:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                return True
            time.sleep(0.1)
        return proc.poll() is not None

    def test_a_recycled_pgid_registration_is_never_signaled(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir, trace_dir = _make_executor_repo(
                root, self._single_slow_gate_plan(), self._sleeping_cargo_body()
            )
            wrong_token_sleeper = self._start_sleeper()
            right_token_sleeper = self._start_sleeper()

            proc = _start_affected_sh(root, bin_dir, trace_dir, extra_args=["--budget-seconds", "3"])
            try:
                workers = self._wait_for_workers_dir(root)
                self.assertIsNotNone(workers, "the cancellation registry never appeared")

                # Forged entries: same pgid, two identities. The wrong-token
                # one simulates a RECYCLED pgid (the recorded lstart belongs
                # to a dead incarnation); the right-token one matches the
                # live sleeper, whose own session makes pgid == pid.
                (workers / f"{wrong_token_sleeper.pid}.worker").write_text(
                    f"{wrong_token_sleeper.pid} Wed Jan  1 00:00:00 2020\n", encoding="utf-8"
                )
                (workers / f"{right_token_sleeper.pid}.worker").write_text(
                    f"{right_token_sleeper.pid} {self._sleeper_token(right_token_sleeper.pid)}\n",
                    encoding="utf-8",
                )

                proc.wait(timeout=60)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
            self.assertNotEqual(proc.returncode, 0, proc.stdout.read() + proc.stderr.read())

            # The budget fired: the real gate is not green.
            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            statuses = {g["gate"]: g["status"] for g in report["gates"]}
            self.assertEqual(statuses["test:slowpar"], "NOT_RUN", statuses)

            # The wrong-token (recycled-looking) registration never signaled
            # its pgid: that sleeper is still alive...
            self.assertIsNone(
                wrong_token_sleeper.poll(),
                "a recycled-looking registration got its pgid signaled",
            )
            # ...while the matching registration did deliver the signal.
            self.assertTrue(
                self._wait_gone(right_token_sleeper),
                "a registration with a matching identity was not signaled",
            )

    def test_sigint_cancels_the_registered_descendants(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir, trace_dir = _make_executor_repo(
                root, self._single_slow_gate_plan(), self._sleeping_cargo_body()
            )
            unrelated = self._start_sleeper()

            proc = _start_affected_sh(
                root,
                bin_dir,
                trace_dir,
                extra_args=["--budget-seconds", "600"],
                deliverable_sigint=True,
            )
            try:
                deadline = time.monotonic() + 30
                started = False
                while time.monotonic() < deadline:
                    for event in _read_trace_events(trace_dir):
                        if event.get("kind") == "run" and event.get("pkg") == "slowpar":
                            started = True
                            break
                    if started:
                        break
                    time.sleep(0.05)
                self.assertTrue(started, "the slow gate never started")
                # Signal only once the cancellation registry holds the
                # worker: the EXIT trap then has exactly the state it must
                # cancel.
                deadline = time.monotonic() + 30
                registered = False
                base = root / "target" / "test-affected"
                while time.monotonic() < deadline:
                    workers = [d / "workers.d" for d in base.glob("run.*")]
                    if any(w.is_dir() and any(w.iterdir()) for w in workers):
                        registered = True
                        break
                    time.sleep(0.05)
                self.assertTrue(registered, "the worker never got registered")
                proc.send_signal(signal.SIGINT)
                proc.wait(timeout=60)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()

            # INT becomes exit 130, and the EXIT trap cancels the registered
            # groups: the gate's process tree dies with the script.
            self.assertEqual(proc.returncode, 130, proc.stdout.read() + proc.stderr.read())
            leftover = subprocess.run(
                ["pgrep", "-f", f"{root}/bin/cargo test -p slowpar"], capture_output=True, text=True
            )
            self.assertEqual(leftover.stdout.strip(), "", "INT left the gate's processes alive")
            # Fencing: the unrelated sleeper is still alive.
            self.assertIsNone(unrelated.poll(), "the unrelated process was killed by INT")


if __name__ == "__main__":
    unittest.main()
