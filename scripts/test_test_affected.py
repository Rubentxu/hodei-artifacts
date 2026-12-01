#!/usr/bin/env python3
"""Unit tests for `scripts/test-affected.py` (HSP-343 AC2/AC3)."""

from __future__ import annotations

import argparse
import importlib.util
from pathlib import Path
import tempfile
import unittest
from unittest import mock

SCRIPT_PATH = Path(__file__).resolve().parent / "test-affected.py"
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


if __name__ == "__main__":
    unittest.main()
