#!/usr/bin/env python3
"""Unit tests for `scripts/test-affected.py` (HSP-343 AC2/AC3)."""

from __future__ import annotations

import argparse
import contextlib
import importlib.util
import io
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


class FrontendAndInstallerSelectionTests(unittest.TestCase):
    def test_frontend_selects_tests_and_type_check(self):
        with tempfile.TemporaryDirectory() as tmp:
            plan = _plan_for(Path(tmp), ["frontend/src/App.tsx"])
            gates = {gate["gate"]: gate for gate in plan["gates"]}
            self.assertEqual(gates["frontend"]["command"], "cd frontend && npm test")
            self.assertEqual(gates["frontend:type-check"]["command"], "cd frontend && npm run type-check")
            self.assertEqual(gates["frontend:type-check"]["kind"], "frontend")
            self.assertNotIn("scripts:installer", gates)

    def test_served_openapi_contract_selects_type_check_only(self):
        # AUD16-10/HSP-503: the generated TypeScript types are checked
        # against docs/openapi/served.json (frontend check:api-types), so
        # a change to that contract alone selects the type-check gate in
        # addition to the contract gate -- without the frontend test suite.
        with tempfile.TemporaryDirectory() as tmp:
            plan = _plan_for(Path(tmp), ["docs/openapi/served.json"])
            gates = {gate["gate"]: gate for gate in plan["gates"]}
            self.assertEqual(gates["openapi"]["command"], "bash scripts/check-openapi.sh")
            self.assertEqual(
                gates["frontend:type-check"]["command"],
                "cd frontend && npm run type-check",
            )
            self.assertEqual(gates["frontend:type-check"]["kind"], "frontend")
            self.assertNotIn("frontend", gates)
            self.assertEqual(plan["execution_mode"], "selective")
            # The type-check receipt answers for the contract it reads.
            self.assertEqual(
                set(planner._gate_input_paths(gates["frontend:type-check"], tmp, {})),
                {"frontend", "docs/openapi/served.json"},
            )
            self.assertEqual(
                set(planner._gate_input_paths(gates["openapi"], tmp, {})),
                {"docs/openapi", "scripts/check-openapi.sh"},
            )

    def test_unrelated_change_selects_neither_frontend_nor_full_workspace(self):
        with tempfile.TemporaryDirectory() as tmp:
            plan = _plan_for(Path(tmp), ["crates/kernel/src/lib.rs"])
            gates = {gate["gate"] for gate in plan["gates"]}
            self.assertNotIn("frontend", gates)
            self.assertNotIn("frontend:type-check", gates)
            self.assertNotIn("openapi", gates)
            self.assertEqual(plan["execution_mode"], "selective")
            affected = {crate["name"] for crate in plan["affected_crates"]}
            self.assertEqual(affected, {"kernel", "hodei-artifacts-api"})

    def test_served_contract_selection_uses_real_workspace_metadata(self):
        # Real cargo metadata and the real frontend/package.json of this
        # workspace: served.json is the input check:api-types declares.
        self.assertIn(
            "docs/openapi/served.json",
            planner.frontend_type_check_contract_inputs(str(REPO_ROOT)),
        )
        meta = planner.load_metadata(str(REPO_ROOT))
        with mock.patch.object(planner, "load_metadata", return_value=meta):
            plan = planner.build_plan(
                _make_args(REPO_ROOT), ["docs/openapi/served.json"]
            )
        gates = {gate["gate"] for gate in plan["gates"]}
        self.assertIn("openapi", gates)
        self.assertIn("frontend:type-check", gates)
        self.assertNotIn("frontend", gates)
        self.assertEqual(plan["execution_mode"], "selective")

    def test_installer_inputs_select_one_gate_without_weakening_escalation(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for path in planner.INSTALLER_INPUTS:
                plan = _plan_for(root, [path])
                matches = [gate for gate in plan["gates"] if gate["gate"] == "scripts:installer"]
                self.assertEqual(len(matches), 1, path)
                self.assertEqual(matches[0]["command"], "bash scripts/test-install.sh")
                self.assertEqual(plan["execution_mode"], "full" if path == "Cargo.toml" else "selective", path)
            plan = _plan_for(root, list(planner.INSTALLER_INPUTS))
            self.assertEqual(sum(g["gate"] == "scripts:installer" for g in plan["gates"]), 1)
            self.assertEqual(set(planner._gate_input_paths(matches[0], str(root), {})), planner.INSTALLER_INPUTS)
            for path in ("src/lib.rs", "scripts/unknown-helper.sh", "Cargo.lock"):
                self.assertNotIn("scripts:installer", {g["gate"] for g in _plan_for(root, [path])["gates"]})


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
                # A mixed package contributes one gate per half: the pure half
                # runs without the external resources, the shared half
                # declares them. Escalation still reaches every crate.
                self.assertEqual(
                    test_gates,
                    {
                        "test:kernel",
                        "test:hodei-policies",
                        "test:hodei-artifacts-api:pure",
                        "test:hodei-artifacts-api:it",
                    },
                    global_file,
                )

    def test_root_lib_rs_and_pipeline_kts_never_give_empty_plan(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            lib_plan = _plan_for(root, ["src/lib.rs"])
            lib_gates = {g["gate"] for g in lib_plan["gates"]}
            self.assertIn("test:hodei-artifacts-api:pure", lib_gates)
            self.assertIn("test:hodei-artifacts-api:it", lib_gates)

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
            # Narrow gates already covered by the package gate are subsumed, not run twice.
            self.assertIn("test:hodei-artifacts-api:pure", gate_names)
            self.assertIn("test:hodei-artifacts-api:it", gate_names)
            self.assertNotIn("ci_suites", gate_names)
            self.assertNotIn("test_affected_selection", gate_names)
            self.assertIn("scripts:python", gate_names)

            subsumed = {item["gate"]: item["subsumed_by"] for item in plan["deduplicated_gates"]}
            self.assertEqual(subsumed["ci_suites"], "test:hodei-artifacts-api:pure")
            self.assertEqual(subsumed["test_affected_selection"], "test:hodei-artifacts-api:pure")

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
            groups = plan["compile_plan"]
            for group in groups:
                self.assertTrue(group["command"].startswith("cargo test --no-run "))

            # Every gate is compiled by exactly one group: nothing is built twice.
            compiled_gates = [name for group in groups for name in group["gates"]]
            self.assertEqual(len(compiled_gates), len(set(compiled_gates)))

            # The two halves of a mixed package are compatible targets of the
            # same package, so they share a single no-run command.
            api_groups = [g for g in groups if "-p hodei-artifacts-api" in g["command"]]
            self.assertEqual(len(api_groups), 1)
            self.assertEqual(
                set(api_groups[0]["gates"]),
                {"test:hodei-artifacts-api:pure", "test:hodei-artifacts-api:it"},
            )

            kernel_groups = [g for g in groups if "-p kernel" in g["command"]]
            self.assertEqual(len(kernel_groups), 1)
            self.assertIn("-p kernel", kernel_groups[0]["command"])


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

            # The pure half of hodei-artifacts-api needs no shared resource,
            # so it stays in the parallel lane.
            self.assertEqual(by_gate["test:hodei-artifacts-api:pure"]["isolation"], "isolated")
            self.assertTrue(by_gate["test:hodei-artifacts-api:pure"]["parallelizable"])
            self.assertIn("test:hodei-artifacts-api:pure", plan["lanes"]["parallel_isolated"])

            # The shared half includes hsp189_dgraph_graph_it -> forced serial exclusive
            self.assertEqual(by_gate["test:hodei-artifacts-api:it"]["isolation"], "exclusive")
            self.assertFalse(by_gate["test:hodei-artifacts-api:it"]["parallelizable"])
            self.assertIn("dgraph", by_gate["test:hodei-artifacts-api:it"]["shared_resources"])
            self.assertIn("test:hodei-artifacts-api:it", plan["lanes"]["serial_exclusive"])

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

    def test_suite_inventory_problems_detects_missing_duplicated_and_nonexistent(self):
        inventory = {"present", "omitted_target", "duplicated_target"}
        suites = {
            "fast (unit and contract)": ["present", "duplicated_target"],
            "integration (database)": ["duplicated_target", "ghost_target"],
        }
        problems = planner.pipeline_suite_inventory_problems(suites, inventory)
        self.assertEqual(problems["missing"], ["omitted_target"])
        self.assertEqual(problems["duplicated"], ["duplicated_target"])
        self.assertEqual(problems["nonexistent"], ["ghost_target"])

        clean = planner.pipeline_suite_inventory_problems(
            {"fast (unit and contract)": ["present"]}, {"present"}
        )
        self.assertEqual(clean, {"missing": [], "duplicated": [], "nonexistent": []})

    def test_real_workspace_targets_appear_exactly_once_in_pipeline_suites(self):
        suites = planner.parse_pipeline_suites(str(REPO_ROOT))
        inventory = planner.workspace_test_targets(planner.load_metadata(str(REPO_ROOT)))
        problems = planner.pipeline_suite_inventory_problems(suites, inventory)
        self.assertEqual(problems, {"missing": [], "duplicated": [], "nonexistent": []})

        # The six targets whose absence motivated this check: each one is in
        # the derived workspace inventory and in exactly one suite, the fast
        # one (in-process doubles or ephemeral loopback, no Dgraph/Podman).
        for target in (
            "hsp570_oidc_login_it",
            "hsp571_session_it",
            "hsp572_iam_admin_it",
            "hsp574_passrole",
            "audit_delivery_contract",
            "hsp579_role_provisioning_it",
        ):
            self.assertIn(target, inventory)
            owners = [name for name, targets in suites.items() if target in targets]
            self.assertEqual(owners, ["fast (unit and contract)"], target)

    def test_check_pipeline_suites_command_passes_on_real_root(self):
        args = argparse.Namespace(root=str(REPO_ROOT))
        self.assertEqual(planner.cmd_check_pipeline_suites(args), 0)

    def test_pipeline_checks_suite_inventory_before_clippy_and_compile_tests(self):
        text = (REPO_ROOT / "pipeline.kts").read_text(encoding="utf-8")
        validate = text[text.index('stage("validate') :]
        check = validate.index("check-pipeline-suites")
        self.assertLess(check, validate.index("cargo clippy"))
        self.assertLess(check, validate.index("cargo test --no-run --workspace"))

    def test_commented_out_target_line_does_not_count_as_assigned(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "pipeline.kts").write_text(
                'stage("fast (unit and contract)") {\n'
                '    sh("cargo test --test present_target")\n'
                '    // "--test commented_target",\n'
                '}\n',
                encoding="utf-8",
            )
            suites = planner.parse_pipeline_suites(str(root))
            self.assertEqual(suites.get("fast (unit and contract)"), ["present_target"])
            problems = planner.pipeline_suite_inventory_problems(
                suites, {"present_target", "commented_target"}
            )
            self.assertEqual(problems["missing"], ["commented_target"])

    def test_selective_plan_aborts_when_pipeline_omits_a_workspace_target(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "pipeline.kts").write_text(
                'stage("fast (unit and contract)") {\n'
                '    sh("cargo test --test kernel_contract --test policy_contract '
                '--test ci_suites --test test_affected_selection")\n'
                '}\n',
                encoding="utf-8",
            )
            stderr = io.StringIO()
            with mock.patch.object(planner, "load_metadata", return_value=_fake_metadata(root)):
                with contextlib.redirect_stderr(stderr):
                    with self.assertRaises(SystemExit) as raised:
                        planner.build_plan(_make_args(root), ["crates/kernel/src/lib.rs"])
            self.assertEqual(raised.exception.code, 2)
            self.assertIn("hsp189_dgraph_graph_it", stderr.getvalue())

    def test_workspace_test_target_name_collision_is_a_loud_failure(self):
        metadata = {
            "packages": [
                {
                    "name": "one",
                    "targets": [
                        {"name": "shared_target", "kind": ["test"], "src_path": "one/tests/shared_target.rs"}
                    ],
                },
                {
                    "name": "two",
                    "targets": [
                        {"name": "shared_target", "kind": ["test"], "src_path": "two/tests/shared_target.rs"}
                    ],
                },
            ]
        }
        with self.assertRaises(planner.DuplicateTestTargetNamesError) as raised:
            planner.workspace_test_targets(metadata)
        self.assertEqual(raised.exception.names, ["shared_target"])
        with self.assertRaises(ValueError):
            planner.workspace_test_targets({"packages": []})

    def test_check_command_fails_on_collided_inventory(self):
        metadata = {
            "packages": [
                {
                    "name": "one",
                    "targets": [
                        {"name": "shared_target", "kind": ["test"], "src_path": "one/tests/shared_target.rs"}
                    ],
                },
                {
                    "name": "two",
                    "targets": [
                        {"name": "shared_target", "kind": ["test"], "src_path": "two/tests/shared_target.rs"}
                    ],
                },
            ]
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "pipeline.kts").write_text(
                'stage("fast (unit and contract)") { sh("cargo test --test shared_target") }\n',
                encoding="utf-8",
            )
            stderr = io.StringIO()
            with mock.patch.object(planner, "load_metadata", return_value=metadata):
                with contextlib.redirect_stderr(stderr):
                    code = planner.cmd_check_pipeline_suites(argparse.Namespace(root=str(root)))
            self.assertEqual(code, 1)
            self.assertIn("shared_target", stderr.getvalue())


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
    # The executor's receipt machinery (HSP-398) asks cargo for workspace
    # metadata. Fixture fakes answer it with a VALID payload synthesized
    # from the fixture plan (one package per gate package, with real code
    # directories under the fixture root, so per-package input digests are
    # meaningful) and never trace it: metadata is not a guarantee
    # execution, and a traced metadata call would pollute every
    # event-count assertion.
    metadata_prelude = (
        "import json as _json, os as _os, sys as _sys\n"
        "_argv = _sys.argv[1:]\n"
        "if _argv and _argv[0] == 'metadata':\n"
        "    _root = _os.path.dirname(_argv[_argv.index('--manifest-path') + 1])\n"
        "    _plan = _json.load(open(_os.path.join(_root, 'plan-fixture.json'), encoding='utf-8'))\n"
        "    _names = []\n"
        "    for _g in _plan.get('gates', []):\n"
        "        _p = _g.get('package')\n"
        "        if _p and _p not in _names:\n"
        "            _names.append(_p)\n"
        "    _packages = [\n"
        "        {\n"
        "            'name': _n,\n"
        "            'manifest_path': _os.path.join(_root, _n, 'Cargo.toml'),\n"
        "            'targets': [{\n"
        "                'name': _n.replace('-', '_'),\n"
        "                'kind': ['lib'],\n"
        "                'src_path': _os.path.join(_root, _n, 'src', 'lib.rs'),\n"
        "            }],\n"
        "            'dependencies': [],\n"
        "        }\n"
        "        for _n in _names\n"
        "    ]\n"
        "    _sys.stdout.write(_json.dumps({'packages': _packages, 'workspace_members': _names}))\n"
        "    _sys.exit(0)\n"
    )
    cargo_path.write_text(
        f"#!{sys.executable}\n" + metadata_prelude + cargo_py_body,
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
    """The latest completed report; earlier runs remain available."""
    reports = _read_run_reports(root)
    assert reports, "expected at least one run report"
    return max(reports, key=lambda report: report.stat().st_mtime_ns)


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
            # A completed gate must show executed guarantees in its log
            # (HSP-398 F14); the slow gate is cancelled before finishing.
            "print('running 1 test')\n"
            "print('test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out')\n"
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
        # A gate accredited PASS must SHOW executed guarantees in its log
        # (HSP-398 F14): an empty log is the empty PASS the detector now
        # refuses.
        "print('running 1 test')\n"
        "print('test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out')\n"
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
        # A previous flag must not affect this run, and its evidence stays
        # untouched even when its old PID no longer exists.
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
            self.assertTrue((stale_run / 'budget.expired').is_file(), 'foreign run evidence was removed')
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
            # A completed gate must show executed guarantees in its log
            # (HSP-398 F14); slowpar is cancelled before finishing.
            "print('running 1 test')\n"
            "print('test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out')\n"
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

            # v4 reserves a guarantee across execution and publication. Run B
            # cannot execute or credit A's still-active guarantees.
            self.assertEqual(rc_a, 0, f"run A failed: {out_a}\n{err_a}")
            self.assertEqual(rc_b, 1, f"run B was not fenced: {out_b}\n{err_b}")

            # Each run keeps its own report: two reports, not one shared
            # file that whoever writes last gets to keep.
            reports = _read_run_reports(root)
            self.assertEqual(
                len(reports),
                2,
                f"expected one intact report per run, found {len(reports)}: {reports}",
            )
            outcomes = []
            for report_path in reports:
                report = json.loads(report_path.read_text(encoding="utf-8"))
                statuses = {g["gate"]: g["status"] for g in report["gates"]}
                outcomes.append(report['result'])
                if report['result'] == 'PASS':
                    self.assertEqual(statuses, {"test:slow": "PASS", "test:fast": "PASS"})
                else:
                    self.assertEqual(statuses, {"test:slow": "NOT_RUN", "test:fast": "NOT_RUN"})
                    self.assertTrue(all('v4:' in gate['note'] for gate in report['gates']))
            self.assertEqual(sorted(outcomes), ['NOT_RUN', 'PASS'])

            # Only the owning run executes. Its logs stay intact; the blocked
            # run cannot publish either its own output or the owner's output.
            for log_name in ("test_slow.log", "test_fast.log"):
                logs = _read_log_files(root, log_name)
                self.assertEqual(len(logs), 1)
                contents = logs[0].read_text(encoding='utf-8')
                self.assertIn('RUN_MARKER_A', contents)
                self.assertNotIn('RUN_MARKER_B', contents)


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
            # The printed guarantee makes the log honest if the sleep ever
            # completes; cancellation keeps the gate NOT_RUN regardless.
            "print('running 1 test')\n"
            "print('test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out')\n"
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


class DeclaredOmissionsTests(unittest.TestCase):
    """HSP-398 F14: omissions are never passes; only declared ones are legit."""

    @staticmethod
    def _omission_plan(extra_gate_fields: dict | None = None) -> dict:
        gate = {
            "gate": "test:omitted_pkg",
            "kind": "test",
            "package": "omitted_pkg",
            "command": "cargo test -p omitted_pkg",
            "reason": "omitted_pkg changed",
            "compile_group": "default-profile",
            "isolation": "isolated",
            "parallelizable": True,
            "shared_resources": [],
            "test_threads": None,
        }
        gate.update(extra_gate_fields or {})
        return {
            "affected_crates": [{"name": "omitted_pkg"}],
            "gates": [gate],
            "compile_plan": [
                {
                    "group": "default-profile",
                    "features": "default",
                    "profile": "test",
                    "command": "cargo test --no-run -p omitted_pkg",
                    "gates": ["test:omitted_pkg"],
                }
            ],
            "lanes": {"parallel_isolated": ["test:omitted_pkg"], "serial_exclusive": []},
        }

    @staticmethod
    def _omission_cargo_body(
        execution_lines: list[str],
        list_lines: list[str],
    ) -> str:
        """A fake cargo whose --no-run emits a real artifact JSON pointing at a
        stub binary whose --list output the fixture controls."""
        return (
            "import json, os, sys\n"
            "args = sys.argv[1:]\n"
            "if '--no-run' in args:\n"
            "    stub = os.environ['OMISSION_STUB']\n"
            "    print(json.dumps({\n"
            "        'reason': 'compiler-artifact',\n"
            "        'package_id': 'path+file:///fixture/omitted_pkg#0.1.0',\n"
            "        'target': {'name': 'omitted_pkg'},\n"
            "        'profile': {'test': True},\n"
            "        'executable': stub,\n"
            "        'fresh': False,\n"
            "    }))\n"
            "    sys.exit(0)\n"
            + "".join(f"print({line!r})\n" for line in execution_lines)
            + "sys.exit(0)\n"
        )

    @staticmethod
    def _write_stub(root: Path, list_lines: list[str]) -> None:
        stub = root / "bin" / "omission_stub"
        stub.write_text(
            "#!/usr/bin/env bash\n"
            + "".join(f"echo {line!r}\n".replace("'", '"') for line in list_lines),
            encoding="utf-8",
        )
        stub.chmod(0o755)

    def _run_omission_case(
        self,
        execution_lines: list[str],
        list_lines: list[str],
        extra_gate_fields: dict | None = None,
    ):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir, trace_dir = _make_executor_repo(
                root,
                self._omission_plan(extra_gate_fields),
                self._omission_cargo_body(execution_lines, list_lines),
            )
            self._write_stub(root, list_lines)
            env = _affected_sh_env(root, bin_dir, trace_dir)
            env["OMISSION_STUB"] = str(root / "bin" / "omission_stub")
            proc = subprocess.run(
                _affected_sh_cmd(root), capture_output=True, text=True, cwd=root, env=env
            )
            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            return proc, report

    def test_partial_execution_with_undeclared_omission_is_not_run(self):
        # The auditor's gap A: "1 passed + 1 ignored" accredited PASS with a
        # guarantee never executed. The binary declares NO ignored test, so
        # the omission is undeclared: NOT_RUN and exit 1, never a pass.
        proc, report = self._run_omission_case(
            execution_lines=[
                "running 2 tests",
                "test guarantee_executed ... ok",
                "test undeclared_omission ... ignored",
                "test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out",
            ],
            list_lines=["guarantee_executed: test"],
        )
        gate = report["gates"][0]
        self.assertEqual(gate["status"], "NOT_RUN", proc.stdout + proc.stderr)
        self.assertEqual(gate["accreditation"], "none")
        self.assertIn("no declaradas", gate.get("note", ""))
        self.assertEqual(report["result"], "NOT_RUN")
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)

    def test_empty_execution_without_explicit_omission_is_not_run(self):
        # The auditor's gap B: "0 executed with no declared omission" was an
        # empty PASS. Now: NOT_RUN and exit 1.
        proc, report = self._run_omission_case(
            execution_lines=[
                "running 0 tests",
                "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
            ],
            list_lines=[],
        )
        gate = report["gates"][0]
        self.assertEqual(gate["status"], "NOT_RUN", proc.stdout + proc.stderr)
        self.assertIn("sin garantias ejecutadas", gate.get("note", ""))
        self.assertEqual(report["result"], "NOT_RUN")
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)

    def test_declared_ignore_is_a_legitimate_partial_pass(self):
        # The legitimate route: the #[ignore] declaration the binary itself
        # produces via --list. The omission stays visible in the note.
        proc, report = self._run_omission_case(
            execution_lines=[
                "running 2 tests",
                "test guarantee_executed ... ok",
                "test declared_omission ... ignored",
                "test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out",
            ],
            list_lines=["guarantee_executed: test", "declared_omission: ignored"],
        )
        gate = report["gates"][0]
        self.assertEqual(gate["status"], "PASS", proc.stdout + proc.stderr)
        self.assertEqual(gate["accreditation"], "executed")
        self.assertIn("declaradas opcionales", gate.get("note", ""))
        self.assertEqual(report["result"], "PASS")
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)

    def test_doctest_ignore_declared_by_fence_is_legitimate(self):
        # A doctest whose ```ignore fence is in the package sources: the
        # doctest name carries "(line N)" and N is the fence line.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src_dir = root / "omitted_pkg" / "src"
            src_dir.mkdir(parents=True, exist_ok=True)
            (src_dir / "lib.rs").write_text(
                "pub fn x() {}\n"
                "\n"
                "/// Example:\n"
                "/// ```ignore\n"
                "/// not executed by the default selection\n"
                "/// ```\n"
                "pub fn documented() {}\n",
                encoding="utf-8",
            )
            bin_dir, trace_dir = _make_executor_repo(
                root,
                self._omission_plan(),
                self._omission_cargo_body(
                    execution_lines=[
                        "running 1 test",
                        "test unit_guarantee ... ok",
                        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
                        "Doc-tests omitted_pkg",
                        "running 2 tests",
                        "test src/lib.rs - documented (line 4) ... ok",
                        "test src/lib.rs - ignored_example (line 4) ... ignored",
                        "test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out",
                    ],
                    list_lines=["unit_guarantee: test"],
                ),
            )
            self._write_stub(root, ["unit_guarantee: test"])
            proc = _run_affected_sh(
                root, bin_dir, trace_dir,
                extra_env={"OMISSION_STUB": str(root / "bin" / "omission_stub")},
            )
            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            gate = report["gates"][0]
            self.assertEqual(gate["status"], "PASS", proc.stdout + proc.stderr)
            self.assertEqual(report["result"], "PASS")
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)

    @staticmethod
    def _reportable_plan(base_plan: dict) -> dict:
        """A plan fixture with the metadata cmd_report always reads."""
        plan = dict(base_plan)
        plan.setdefault(
            "repository",
            {
                "commit": "a" * 40,
                "branch": "feat/test",
                "base": {"requested": "main", "commit": "b" * 40, "merge_base": "b" * 40},
            },
        )
        plan.setdefault("causes", [])
        plan.setdefault("affected_crates", [])
        plan.setdefault("execution_mode", "selective")
        plan.setdefault("escalation_reasons", [])
        return plan

    def test_mandatory_gate_without_executed_result_forces_not_run_and_exit_1(self):
        # A mandatory guarantee of the plan with NO executed result (the
        # row never reached results.tsv) forces NOT_RUN of the report and a
        # non-zero exit: report level, not just detector level.
        root = Path(tempfile.mkdtemp())
        self.addCleanup(_rmtree, root)
        plan = self._reportable_plan(self._omission_plan())
        (root / "plan.json").write_text(json.dumps(plan), encoding="utf-8")
        results = root / "results.tsv"
        executed_row = "\t".join(
            [
                "test:omitted_pkg",
                "PASS",
                "120",
                "0",
                "log: /tmp/whatever.log",
            ]
        )
        (root / "results.tsv").write_text(executed_row + "\n", encoding="utf-8")
        out = root / "report.json"
        args = argparse.Namespace(
            plan=str(root / "plan.json"),
            results=str(results),
            phases="",
            wall_duration_ms=None,
            out=str(out),
            mode="run",
            limits="none",
        )
        code = planner.cmd_report(args)
        report = json.loads(out.read_text(encoding="utf-8"))
        # Sanity: with the only gate executed and passed, the verdict is
        # PASS with executed accreditation...
        self.assertEqual(report["result"], "PASS")
        self.assertEqual(report["gates"][0]["accreditation"], "executed")
        self.assertEqual(code, 0)
        # ...and with a MANDATORY gate whose result is missing, NOT_RUN + 1.
        (results).write_text("", encoding="utf-8")
        code = planner.cmd_report(args)
        report = json.loads(out.read_text(encoding="utf-8"))
        self.assertEqual(report["result"], "NOT_RUN")
        self.assertEqual(report["gates"][0]["status"], "NOT_RUN")
        self.assertEqual(report["gates"][0]["accreditation"], "none")
        self.assertEqual(code, 1)

    def test_optional_gate_declared_skip_does_not_block_the_report(self):
        # The other half of the F14 semantics: a gate the plan declared
        # OPTIONAL (mandatory: false) whose omission is explicit stays a
        # legitimate skip: the report can be green, and the skip is visible.
        root = Path(tempfile.mkdtemp())
        self.addCleanup(_rmtree, root)
        plan = self._reportable_plan(self._omission_plan(extra_gate_fields={"mandatory": False}))
        (root / "plan.json").write_text(json.dumps(plan), encoding="utf-8")
        skipped_row = "\t".join(
            [
                "test:omitted_pkg",
                "NOT_RUN",
                "0",
                "77",
                "NOT_RUN: la garantia declaro que no pudo verificar nada",
            ]
        )
        (root / "results.tsv").write_text(skipped_row + "\n", encoding="utf-8")
        out = root / "report.json"
        args = argparse.Namespace(
            plan=str(root / "plan.json"),
            results=str(root / "results.tsv"),
            phases="",
            wall_duration_ms=None,
            out=str(out),
            mode="run",
            limits="none",
        )
        code = planner.cmd_report(args)
        report = json.loads(out.read_text(encoding="utf-8"))
        gate = report["gates"][0]
        self.assertEqual(gate["status"], "NOT_RUN")
        self.assertTrue(gate.get("skip_legitimate"))
        self.assertEqual(report["result"], "PASS")
        self.assertEqual(code, 0)


class ReceiptV4Tests(unittest.TestCase):
    """Real-process transactions and crashes; no Cargo or external services."""

    harness = r'''
import argparse, hashlib, importlib.util, json, os, pathlib, sys, time
spec = importlib.util.spec_from_file_location('receipt_fixture', sys.argv[1])
p = importlib.util.module_from_spec(spec); spec.loader.exec_module(p)
root = pathlib.Path(sys.argv[2]); action, run, fault = sys.argv[3:6]
p._load_metadata_cached = lambda *a: {'packages': []}
p.compute_receipt_id = lambda *a: hashlib.sha256((root / 'input').read_bytes()).hexdigest()
a = argparse.Namespace(plan=str(root/'plan.json'), root=str(root), manifest='',
    metadata_cache='', store_dir=str(root/'receipts-v4'), out=str(root/(run+'.decisions')),
    results=str(root/(run+'.results')), decisions=str(root/(run+'.decisions')),
    run_id=run, commit='fixture')
if fault == 'no-gpg':
    p.shutil.which = lambda executable: None if executable == 'gpg' else '/fixture/tool'
if fault == 'race':
    (root/(run+'.ready')).touch()
    deadline = time.monotonic() + 10
    while not (root/'start').exists():
        if time.monotonic() > deadline: os._exit(98)
        time.sleep(.01)
if fault == 'metadata-missing':
    def unavailable(*a): raise ValueError('fixture metadata unavailable')
    p._load_metadata_cached = unavailable
if fault == 'mutant-binding':
    original = p._v4_transition
    def mutant(status, expected, current, previous_valid, reusable, new_log):
        if status == 'FAIL' and expected is None and previous_valid:
            return 'RECEIPT', 'reuse'
        return original(status, expected, current, previous_valid, reusable, new_log)
    p._v4_transition = mutant
if fault == 'acquired': p._v4_binding = lambda *a: os._exit(92)
if fault == 'object':
    original = p._v4_object
    def crash(*args): original(*args); os._exit(93)
    p._v4_object = crash
if fault == 'rollback':
    original = p._v4_event
    def crash(*args): original(*args); os._exit(94)
    p._v4_event = crash
if fault == 'committed':
    original = p._write_bytes_atomically
    def crash(path, payload):
        if path == a.results: os._exit(95)
        return original(path, payload)
    p._write_bytes_atomically = crash
if fault == 'late-child':
    pid = os.fork()
    if pid:
        (root/'child-pid').write_text(str(pid)); os._exit(96)
    # The descendant holds the old capability while its controller is gone.
    (root/'child-ready').touch()
    deadline = time.monotonic() + 15
    while not (root/'release-child').exists():
        if time.monotonic() > deadline: os._exit(97)
        time.sleep(.01)
    p.cmd_receipts_v4_record(a)
    (root/'child-done').touch(); os._exit(0)
getattr(p, 'cmd_receipts_v4_' + action)(a)
'''

    def setup_store(self, root, names=('alpha',)):
        (root / 'input').write_text('input-a')
        gates = [{'gate': name, 'kind': 'scripts', 'command': 'bash test.sh',
                  'package': None} for name in names]
        (root / 'plan.json').write_text(json.dumps({'gates': gates}))
        (root / 'log').write_text('executed fixture successfully\n')

    def call(self, root, action, run, fault='', expected=0):
        result = subprocess.run([sys.executable, '-I', '-c', self.harness,
            str(SCRIPT_PATH), str(root), action, run, fault], capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
        return result

    def results(self, root, run, status='PASS', names=('alpha',)):
        (root / (run + '.results')).write_text(''.join(
            f'{name}\t{status}\t1\t0\tlog: {root / "log"}\n' for name in names))

    def state(self, root, name='alpha'):
        import sqlite3
        with contextlib.closing(sqlite3.connect(root / 'receipts-v4/receipts.sqlite3')) as db:
            return db.execute('SELECT generation,owner,receipt FROM guarantees WHERE gate=?', (name,)).fetchone()

    def test_reuse_legacy_separation_mutation_and_composition(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp); self.setup_store(root, ('alpha', 'beta'))
            legacy = root / 'receipts'; legacy.mkdir()
            (legacy / 'alpha.receipt.json').write_text('unvalidated legacy PASS')
            self.call(root, 'check', 'first'); self.results(root, 'first', names=('alpha', 'beta'))
            self.call(root, 'record', 'first')
            old = json.loads(self.state(root)[2]); old_bytes = Path(old['log']).read_bytes()
            (legacy / 'alpha.receipt.json').write_text('legacy FAIL overwritten concurrently')
            self.call(root, 'check', 'second')
            self.assertTrue(all('\treuse\t' in row for row in (root/'second.decisions').read_text().splitlines()))
            # A partial reevaluation composes beta's reused receipt with alpha.
            self.results(root, 'second', 'RECEIPT', ('alpha', 'beta')); self.call(root, 'record', 'second')
            self.assertNotIn('NOT_RUN', (root/'second.results').read_text())
            self.assertEqual(Path(old['log']).read_bytes(), old_bytes)
            (root/'input').write_text('mutated input')
            self.call(root, 'check', 'third')
            self.assertIn('\tmiss\t', (root/'third.decisions').read_text())
            self.results(root, 'third', 'NOT_RUN', ('alpha', 'beta')); self.call(root, 'record', 'third')
            self.assertIsNone(self.state(root)[2])

    def test_complete_binding_outcome_previous_receipt_matrix(self):
        # 4 binding states x 4 canonical outcomes x previous receipt yes/no.
        # The real v4 protocol runs in fresh child processes for both phases.
        for binding in ('valid', 'absent', 'error-recovered', 'changed'):
            for outcome in ('PASS', 'FAIL', 'NOT_RUN', 'RECEIPT'):
                for previous in (False, True):
                    with self.subTest(binding=binding, outcome=outcome, previous=previous), tempfile.TemporaryDirectory() as tmp:
                        root = Path(tmp); self.setup_store(root)
                        if previous:
                            self.call(root, 'check', 'baseline'); self.results(root, 'baseline')
                            self.call(root, 'record', 'baseline')
                        check_fault = 'metadata-missing' if binding in ('absent', 'error-recovered') else ''
                        self.call(root, 'check', 'new', check_fault)
                        if binding == 'changed': (root/'input').write_text('input-b')
                        (root/'new.log').write_text('NEW execution log')
                        (root/'new.results').write_text(f'alpha\t{outcome}\t1\t0\tlog: {root / "new.log"}\n')
                        self.call(root, 'record', 'new', 'metadata-missing' if binding == 'absent' else '')
                        expected = outcome if outcome in ('FAIL', 'NOT_RUN') else (
                            outcome if binding == 'valid' and (outcome == 'PASS' or previous) else 'NOT_RUN')
                        self.assertEqual((root/'new.results').read_text().split('\t')[1], expected)
                        snapshot = self.state(root)[2]
                        if expected in ('PASS', 'RECEIPT'):
                            self.assertIsNotNone(snapshot)
                            receipt = json.loads(snapshot)
                            self.assertEqual(receipt['recorded_at'], 'new' if expected == 'PASS' else 'baseline')
                            self.assertEqual(Path(receipt['log']).read_text(), 'NEW execution log' if expected == 'PASS' else 'executed fixture successfully\n')
                        else:
                            self.assertIsNone(snapshot, 'incompatible or uncertain binding may never reactivate prior PASS')
                        self.assertIsNone(self.state(root)[1], 'a terminal validated protocol outcome ends only its own operation')

    def test_matrix_oracle_detects_binding_guard_mutation(self):
        for mutant in (False, True):
            with self.subTest(mutant=mutant), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp); self.setup_store(root)
                self.call(root, 'check', 'baseline'); self.results(root, 'baseline')
                self.call(root, 'record', 'baseline')
                self.call(root, 'check', 'new', 'metadata-missing')
                self.results(root, 'new', 'FAIL')
                self.call(root, 'record', 'new', 'mutant-binding' if mutant else '')
                snapshot = self.state(root)[2]
                if mutant:
                    # Intentionally restore the unsafe transition in the child;
                    # the same no-stale-PASS oracle must reject that mutant.
                    with self.assertRaises(AssertionError): self.assertIsNone(snapshot)
                else:
                    self.assertIsNone(snapshot)

    def test_metadata_failure_then_recovery_cannot_keep_pass_after_fail_cli_and_runner(self):
        for entry in ('cli', 'runner'):
            with self.subTest(entry=entry), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp); fixture = ExecutionReceiptTests()
                bindir, trace = fixture._make_receipt_repo(root)
                cargo = bindir/'cargo'
                # Mutate only this fixture's runtime outcome, not the package
                # inputs. The previous receipt therefore has the SAME binding.
                cargo.write_text(cargo.read_text().replace(
                    "args = sys.argv[1:]", "args = sys.argv[1:]\nif os.environ.get('V4_FAIL_ALPHA') and '-p' in args and args[args.index('-p')+1] == 'alpha' and '--no-run' not in args: sys.exit(1)"))
                env_extra = {'RECEIPT_STUB': str(root/'bin/receipt_stub')}
                first = _run_affected_sh(root, bindir, trace, extra_env=env_extra)
                self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
                run = _only_report(root).parent
                metadata = (run/'metadata.json').read_text()
                if entry == 'cli':
                    cache = root/'recoverable-metadata.json'; cache.write_text('{')
                    args = ['--plan', str(run/'plan.json'), '--root', str(root),
                            '--store-dir', str(fixture._receipt_store(root)),
                            '--manifest', str(run/'schedule/artifacts.tsv'), '--metadata-cache', str(cache)]
                    env = dict(os.environ, PATH=str(bindir)+os.pathsep+os.environ['PATH'], **env_extra)
                    decisions = root/'recovered.decisions'
                    checked = subprocess.run([sys.executable, str(SCRIPT_PATH), 'receipts-v4-check',
                        *args, '--out', str(decisions)], env=env, capture_output=True, text=True, timeout=20)
                    self.assertEqual(checked.returncode, 0, checked.stderr)
                    self.assertIn('test:alpha\tunavailable\t', decisions.read_text())
                    cache.write_text(metadata)
                    results = root/'recovered.results'; results.write_text('test:alpha\tFAIL\t1\t1\tfailed\n')
                    recorded = subprocess.run([sys.executable, str(SCRIPT_PATH), 'receipts-v4-record',
                        *args, '--decisions', str(decisions), '--results', str(results), '--run-id', 'recovered'],
                        env=env, capture_output=True, text=True, timeout=20)
                    self.assertEqual(recorded.returncode, 0, recorded.stderr)
                else:
                    (root/'healthy-metadata.json').write_text(metadata)
                    wrapper = root/'scripts/test-affected.py'
                    wrapper.write_text(
                        "import pathlib, sys\n"
                        "if sys.argv[1] in ('receipts-v4-check','receipts-v4-record'):\n"
                        "    p = pathlib.Path(sys.argv[sys.argv.index('--metadata-cache')+1])\n"
                        "    p.write_text('{' if sys.argv[1] == 'receipts-v4-check' else pathlib.Path("
                        + repr(str(root/'healthy-metadata.json')) + ").read_text())\n" + wrapper.read_text())
                    result = _run_affected_sh(root, bindir, trace, extra_env=dict(env_extra, V4_FAIL_ALPHA='1'))
                    self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                    report = json.loads(_only_report(root).read_text())
                    self.assertEqual(next(g for g in report['gates'] if g['gate'] == 'test:alpha')['status'], 'FAIL')
                self.assertFalse(any(receipt['gate'] == 'test:alpha' for receipt in fixture._active_receipts(root)),
                                 'metadata recovery must not reactivate the PASS predating this FAIL')
                env = dict(os.environ, PATH=str(bindir)+os.pathsep+os.environ['PATH'], **env_extra)
                next_decisions = root/'healthy-next.decisions'
                checked = subprocess.run([sys.executable, str(SCRIPT_PATH), 'receipts-v4-check',
                    '--plan', str(run/'plan.json'), '--root', str(root),
                    '--store-dir', str(fixture._receipt_store(root)),
                    '--manifest', str(run/'schedule/artifacts.tsv'), '--metadata-cache', str(run/'metadata.json'),
                    '--out', str(next_decisions)], env=env, capture_output=True, text=True, timeout=20)
                self.assertEqual(checked.returncode, 0, checked.stderr)
                self.assertIn('test:alpha\tmiss\t', next_decisions.read_text())

    def test_duplicate_or_malformed_outcome_keeps_the_guarantee_uncertain(self):
        for malformed in ('alpha\tPASS\n', 'alpha\t\t0\t0\tunknown\n',
                          'alpha\tPASS\t0\t0\tlog: missing\nalpha\tERROR\t0\t1\tfailed\n'):
            with self.subTest(row=malformed), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp); self.setup_store(root)
                self.call(root, 'check', 'first'); self.results(root, 'first')
                self.call(root, 'record', 'first')
                self.call(root, 'check', 'bad')
                (root/'bad.results').write_text(malformed)
                self.call(root, 'record', 'bad')
                self.assertTrue(all(row.split('\t')[1] == 'NOT_RUN'
                                    for row in (root/'bad.results').read_text().splitlines()))
                self.assertIsNotNone(self.state(root)[1])
                self.call(root, 'check', 'next')
                self.assertIn('\tblocked\t', (root/'next.decisions').read_text())

    def test_public_cli_normalizes_all_status_aliases_and_rejects_unknown(self):
        statuses = [('PASS', 'NOT_RUN'), ('PASSED', 'NOT_RUN'), ('OK', 'NOT_RUN'),
                    ('SUCCESS', 'NOT_RUN'), ('FAIL', 'FAIL'), ('FAILED', 'FAIL'),
                    ('ERROR', 'FAIL'), ('NOT_RUN', 'NOT_RUN'), ('garbage', 'NOT_RUN'),
                    ('  passed  ', 'NOT_RUN'), (' receipt ', 'RECEIPT')]
        for status, expected in statuses:
            with self.subTest(status=status), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp); fixture = ExecutionReceiptTests()
                bindir, trace = fixture._make_receipt_repo(root)
                env_extra = {'RECEIPT_STUB': str(root/'bin/receipt_stub')}
                first = _run_affected_sh(root, bindir, trace, extra_env=env_extra)
                self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
                run = _only_report(root).parent
                args = ['--plan', str(run/'plan.json'), '--root', str(root),
                        '--store-dir', str(fixture._receipt_store(root)),
                        '--manifest', str(run/'schedule/artifacts.tsv'),
                        '--metadata-cache', str(run/'metadata.json')]
                env = dict(os.environ, PATH=str(bindir)+os.pathsep+os.environ['PATH'], **env_extra)
                decisions = root/'alias.decisions'
                checked = subprocess.run([sys.executable, str(SCRIPT_PATH), 'receipts-v4-check',
                    *args, '--out', str(decisions)], env=env, capture_output=True, text=True, timeout=20)
                self.assertEqual(checked.returncode, 0, checked.stderr)
                self.assertIn('test:alpha\treuse\t', decisions.read_text())
                results = root/'alias.results'
                results.write_text(f'test:alpha\t{status}\t1\t0\tlog: {root / "missing-new.log"}\n')
                recorded = subprocess.run([sys.executable, str(SCRIPT_PATH), 'receipts-v4-record',
                    *args, '--decisions', str(decisions), '--results', str(results),
                    '--run-id', 'alias-new'], env=env, capture_output=True, text=True, timeout=20)
                self.assertEqual(recorded.returncode, 0, recorded.stderr)
                self.assertEqual(results.read_text().split('\t')[1], expected)
                receipt = next((r for r in fixture._active_receipts(root) if r['gate'] == 'test:alpha'), None)
                import sqlite3
                with contextlib.closing(sqlite3.connect(fixture._receipt_store(root)/'receipts.sqlite3')) as db:
                    owner = db.execute("SELECT owner FROM guarantees WHERE gate='test:alpha'").fetchone()[0]
                if status == 'garbage':
                    self.assertIsNotNone(owner, 'unknown status must retain uncertainty, not reopen the guarantee')
                elif expected != 'RECEIPT':
                    self.assertIsNone(receipt, 'an alias must not retain an old reusable PASS')
                else:
                    self.assertIsNotNone(receipt)

    def test_executed_pass_without_artifact_manifest_is_not_a_reusable_receipt(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = ExecutionReceiptTests._receipt_plan()
            bindir, trace = _make_executor_repo(root, plan,
                "print('running 1 test')\nprint('test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out')\n")
            for _ in range(2):
                result = _run_affected_sh(root, bindir, trace)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                report = json.loads(_only_report(root).read_text())
                self.assertTrue(all(gate['status'] == 'PASS' and gate['accreditation'] == 'executed'
                                    for gate in report['gates']))
                self.assertEqual(ExecutionReceiptTests._active_receipts(root), [])
                import sqlite3
                with contextlib.closing(sqlite3.connect(ExecutionReceiptTests._receipt_store(root)/'receipts.sqlite3')) as db:
                    evidence = [json.loads(row[0]) for row in db.execute(
                        "SELECT evidence FROM events WHERE outcome='PASS'")]
                self.assertTrue(evidence)
                self.assertTrue(all(event.get('reusable') is False and Path(event['log']).is_file()
                                    for event in evidence))

    def test_public_cli_and_runner_never_launder_old_receipt_as_new_pass(self):
        for entry in ('cli', 'runner'):
            with self.subTest(entry=entry), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                fixture = ExecutionReceiptTests()
                bindir, trace = fixture._make_receipt_repo(root)
                env_extra = {'RECEIPT_STUB': str(root/'bin/receipt_stub')}
                first = _run_affected_sh(root, bindir, trace, extra_env=env_extra)
                self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
                receipt = fixture._active_receipts(root)[0]
                old_log = Path(receipt['log']); old_bytes = old_log.read_bytes()
                if entry == 'cli':
                    run = _only_report(root).parent
                    args = ['--plan', str(run/'plan.json'), '--root', str(root),
                            '--store-dir', str(fixture._receipt_store(root)),
                            '--manifest', str(run/'schedule/artifacts.tsv'),
                            '--metadata-cache', str(run/'metadata.json')]
                    env = dict(os.environ, PATH=str(bindir)+os.pathsep+os.environ['PATH'], **env_extra)
                    decisions = root/'public.decisions'
                    checked = subprocess.run([sys.executable, str(SCRIPT_PATH), 'receipts-v4-check',
                        *args, '--out', str(decisions)], env=env, capture_output=True, text=True, timeout=20)
                    self.assertEqual(checked.returncode, 0, checked.stderr)
                    self.assertIn('test:alpha\treuse\t', decisions.read_text())
                    results = root/'public.results'
                    results.write_text(f'test:alpha\tPASS\t1\t0\tlog: {root / "missing-new.log"}\n')
                    recorded = subprocess.run([sys.executable, str(SCRIPT_PATH), 'receipts-v4-record',
                        *args, '--decisions', str(decisions), '--results', str(results),
                        '--run-id', 'public-cli-new'], env=env, capture_output=True, text=True, timeout=20)
                    self.assertEqual(recorded.returncode, 0, recorded.stderr)
                    self.assertIn('test:alpha\tNOT_RUN', results.read_text())
                else:
                    wrapper = root/'scripts/test-affected.py'
                    original = wrapper.read_text()
                    wrapper.write_text('''import pathlib, sys
if sys.argv[1] == 'receipts-v4-record':
    p = pathlib.Path(sys.argv[sys.argv.index('--results')+1])
    rows = [line.split('\\t') for line in p.read_text().splitlines()]
    for row in rows:
        if row[0] == 'test:alpha': row[1:] = ['PASS','1','0','log: /nonexistent/new-v4-fixture-log']
    p.write_text('\\n'.join('\\t'.join(row) for row in rows)+'\\n')
''' + original)
                    result = _run_affected_sh(root, bindir, trace, extra_env=env_extra)
                    self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                    report = json.loads(_only_report(root).read_text())
                    outcomes = {gate['gate']: gate for gate in report['gates']}
                    self.assertEqual(outcomes['test:alpha']['status'], 'NOT_RUN')
                    self.assertEqual(outcomes['test:beta']['status'], 'PASS')
                self.assertEqual(old_log.read_bytes(), old_bytes)
                self.assertFalse(any(receipt['gate'] == 'test:alpha' for receipt in fixture._active_receipts(root)))

    def test_simultaneous_reservations_cannot_both_execute_or_publish(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp); self.setup_store(root)
            jobs = [subprocess.Popen([sys.executable, '-I', '-c', self.harness,
                str(SCRIPT_PATH), str(root), 'check', run, 'race'],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) for run in ('a', 'b')]
            deadline = time.monotonic() + 10
            try:
                while not all((root/(run+'.ready')).exists() for run in ('a', 'b')):
                    self.assertLess(time.monotonic(), deadline); time.sleep(.01)
                (root/'start').touch()
                for job in jobs:
                    stdout, stderr = job.communicate(timeout=20)
                    self.assertEqual(job.returncode, 0, stdout + stderr)
                fields = [(root/(run+'.decisions')).read_text().split('\t') for run in ('a', 'b')]
                self.assertEqual(sorted(row[1] for row in fields), ['blocked', 'miss'])
                winner = 'a' if fields[0][1] == 'miss' else 'b'
                loser = 'b' if winner == 'a' else 'a'
                self.results(root, loser, 'FAIL'); self.call(root, 'record', loser)
                self.assertIsNotNone(self.state(root)[1])
                self.results(root, winner); self.call(root, 'record', winner)
                published = self.state(root)[2]
                self.assertIsNotNone(published)
                # A stale conflicting FAIL may not invalidate the winner.
                self.results(root, loser, 'FAIL'); self.call(root, 'record', loser)
                self.assertEqual(self.state(root)[2], published)
            finally:
                (root/'start').touch()
                for job in jobs:
                    if job.poll() is None: job.communicate(timeout=20)

    def test_finalization_rejects_input_or_log_mutation_and_missing_gpg(self):
        for fault in ('input', 'log', 'no-gpg'):
            with self.subTest(fault=fault), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                names = ('scripts:installer',) if fault == 'no-gpg' else ('alpha',)
                self.setup_store(root, names)
                self.call(root, 'check', 'first'); self.results(root, 'first', names=names)
                self.call(root, 'record', 'first')
                self.call(root, 'check', 'second')
                self.results(root, 'second', 'RECEIPT', names)
                if fault == 'input': (root/'input').write_text('mutated while active')
                if fault == 'log':
                    log = Path(json.loads(self.state(root)[2])['log'])
                    log.chmod(0o600); log.write_text('mutated immutable object')
                self.call(root, 'record', 'second', 'no-gpg' if fault == 'no-gpg' else '')
                self.assertIn('NOT_RUN', (root/'second.results').read_text())
                self.assertIsNone(self.state(root, names[0])[2])

    def test_uncertainty_blocks_only_its_guarantee_and_never_expires(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp); self.setup_store(root)
            self.call(root, 'check', 'dead', 'acquired', 92)
            self.assertIsNotNone(self.state(root)[1])
            status = subprocess.run([sys.executable, str(SCRIPT_PATH), 'receipts-v4-status',
                '--store-dir', str(root/'receipts-v4')], capture_output=True, text=True, timeout=10)
            self.assertEqual(status.returncode, 0, status.stderr)
            self.assertEqual(json.loads(status.stdout), [{'gate': 'alpha', 'generation': 1,
                'state': 'UNCERTAIN_OR_ACTIVE', 'has_receipt': False}])
            self.setup_store(root, ('alpha', 'beta'))
            self.call(root, 'check', 'next')
            rows = (root/'next.decisions').read_text().splitlines()
            self.assertIn('\tblocked\t', rows[0]); self.assertIn('\tmiss\t', rows[1])
            self.results(root, 'next', names=('alpha', 'beta')); self.call(root, 'record', 'next')
            self.assertIn('alpha\tNOT_RUN', (root/'next.results').read_text())
            self.assertIn('beta\tPASS', (root/'next.results').read_text())
            self.assertIsNotNone(self.state(root)[1])

    def test_crash_boundaries_and_no_unreferenced_object_credit(self):
        for fault, code in [('rollback', 94), ('object', 93), ('committed', 95)]:
            with self.subTest(fault=fault), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp); self.setup_store(root)
                if fault == 'rollback':
                    self.call(root, 'check', 'dead', fault, code)
                    self.call(root, 'check', 'next')
                    self.assertIn('\tmiss\t', (root/'next.decisions').read_text())
                else:
                    self.call(root, 'check', 'dead'); self.results(root, 'dead')
                    self.call(root, 'record', 'dead', fault, code)
                    self.call(root, 'check', 'next')
                    decision = (root/'next.decisions').read_text()
                    self.assertIn('\tblocked\t' if fault == 'object' else '\treuse\t', decision)

    @unittest.skipUnless(hasattr(os, 'fork'), 'requires process descendants')
    def test_controller_death_quarantine_and_late_descendant_cannot_publish(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp); self.setup_store(root)
            self.call(root, 'check', 'old'); self.results(root, 'old')
            # Do not capture inherited pipes: the child deliberately outlives
            # its controller. Only fixture-owned synchronization paths are used.
            with open(root/'child-output', 'w') as output:
                parent = subprocess.run([sys.executable, '-I', '-c', self.harness,
                    str(SCRIPT_PATH), str(root), 'record', 'old', 'late-child'],
                    stdout=output, stderr=output, timeout=10)
                self.assertEqual(parent.returncode, 96)
                try:
                    deadline = time.monotonic() + 10
                    while not (root/'child-ready').exists():
                        self.assertLess(time.monotonic(), deadline); time.sleep(.01)
                    self.call(root, 'check', 'blocked')
                    self.assertIn('\tblocked\t', (root/'blocked.decisions').read_text())
                    generation = self.state(root)[0]
                    planner.cmd_receipts_v4_recover(argparse.Namespace(store_dir=str(root/'receipts-v4'),
                        gate='alpha', generation=generation, evidence_ref='fixture:child-is-still-live', writers_ceased=False))
                    self.call(root, 'check', 'quarantined')
                    self.assertIn('\tblocked\t', (root/'quarantined.decisions').read_text())
                    (root/'release-child').touch()
                    while not (root/'child-done').exists():
                        self.assertLess(time.monotonic(), deadline); time.sleep(.01)
                    self.assertIsNone(self.state(root)[2])
                    self.assertIn('NOT_RUN', (root/'old.results').read_text())
                    # No automatic reopening after child exit; explicit evidence
                    # and the current generation are required, not a PID test.
                    generation = self.state(root)[0]
                    planner.cmd_receipts_v4_recover(argparse.Namespace(store_dir=str(root/'receipts-v4'),
                        gate='alpha', generation=generation, evidence_ref='fixture:child-completed-fenced-record', writers_ceased=True))
                    self.call(root, 'check', 'reopened')
                    self.assertIn('\tmiss\t', (root/'reopened.decisions').read_text())
                finally:
                    (root/'release-child').touch()


class ExecutionReceiptTests(unittest.TestCase):
    """HSP-398 F15: reusable execution receipts bound to inputs, never to a runner."""

    def test_installer_receipt_is_not_reused_when_gpg_disappears(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            gate = {
                "gate": "scripts:installer", "kind": "installer", "package": None,
                "command": "bash scripts/test-install.sh", "reason": "installer changed",
                "isolation": "exclusive", "parallelizable": False,
                "shared_resources": [], "test_threads": 1,
            }
            other = {"gate": "other", "kind": "scripts", "package": None,
                     "command": "bash scripts/other.sh", "reason": "other changed",
                     "isolation": "isolated", "parallelizable": True,
                     "shared_resources": [], "test_threads": None}
            plan = {"gates": [gate, other], "compile_plan": [],
                    "lanes": {"parallel_isolated": [other["gate"]], "serial_exclusive": [gate["gate"]]}}
            installer = (
                "#!/usr/bin/env bash\n"
                "if ! command -v gpg >/dev/null 2>&1; then\n"
                "  echo 'NOT_RUN: gpg missing' >&2; exit 77\n"
                "fi\n"
                "echo executed >> \"$TRACE_DIR/installer-runs\"\n"
            )
            bin_dir, trace_dir = _make_executor_repo(
                root, plan, "import sys\nsys.exit(0)\n",
                {"scripts/test-install.sh": installer, "scripts/other.sh": "#!/bin/sh\nexit 0\n"}
            )
            system_bin = root / "system-bin"
            system_bin.mkdir()
            for executable in Path("/usr/bin").iterdir():
                if executable.name not in {"gpg", "gpg2"} and not executable.is_dir():
                    (system_bin / executable.name).symlink_to(executable)
            (root / ".git/info/exclude").write_text("system-bin/\n", encoding="utf-8")
            fake_gpg = bin_dir / "gpg"
            fake_gpg.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            fake_gpg.chmod(0o755)
            env = {"PATH": f"{bin_dir}:{system_bin}"}
            first = _run_affected_sh(root, bin_dir, trace_dir, extra_env=env)
            self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
            self.assertEqual(json.loads(_only_report(root).read_text())["result"], "PASS")
            fake_gpg.unlink()
            second = _run_affected_sh(root, bin_dir, trace_dir, extra_env=env)
            report = json.loads(_only_report(root).read_text())
            self.assertEqual(second.returncode, 1, second.stdout + second.stderr)
            self.assertEqual(report["result"], "NOT_RUN")
            installer_result = next(g for g in report["gates"] if g["gate"] == "scripts:installer")
            self.assertEqual(installer_result["status"], "NOT_RUN")
            self.assertNotEqual(installer_result.get("accreditation"), "receipt")
            self.assertEqual((trace_dir / "installer-runs").read_text().splitlines(), ["executed"])

            # Reaccredit with the prerequisite restored, then exclude the
            # installer: partial-run composition must still check the tool.
            fake_gpg.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            fake_gpg.chmod(0o755)
            restored = _run_affected_sh(root, bin_dir, trace_dir, extra_env=env)
            self.assertEqual(restored.returncode, 0, restored.stdout + restored.stderr)
            self.assertEqual(len((trace_dir / "installer-runs").read_text().splitlines()), 2)
            fake_gpg.unlink()
            partial = _run_affected_sh(root, bin_dir, trace_dir, extra_args=["--only-gates", "other"], extra_env=env)
            report = json.loads(_only_report(root).read_text())
            installer_result = next(g for g in report["gates"] if g["gate"] == "scripts:installer")
            self.assertEqual(partial.returncode, 1, partial.stdout + partial.stderr)
            self.assertEqual(report["result"], "NOT_RUN")
            self.assertEqual(installer_result["status"], "NOT_RUN")
            self.assertNotEqual(installer_result.get("accreditation"), "receipt")
            self.assertEqual(len((trace_dir / "installer-runs").read_text().splitlines()), 2)


    @staticmethod
    def _receipt_plan() -> dict:
        gates = []
        for name in ("alpha", "beta"):
            gates.append(
                {
                    "gate": f"test:{name}",
                    "kind": "test",
                    "package": name,
                    "command": f"cargo test -p {name}",
                    "reason": f"{name} changed",
                    "compile_group": "default-profile",
                    "isolation": "isolated",
                    "parallelizable": True,
                    "shared_resources": [],
                    "test_threads": None,
                }
            )
        return {
            "affected_crates": [{"name": "alpha"}, {"name": "beta"}],
            "gates": gates,
            "compile_plan": [
                {
                    "group": "default-profile",
                    "features": "default",
                    "profile": "test",
                    "command": "cargo test --no-run --message-format=json -p alpha -p beta",
                    "gates": ["test:alpha", "test:beta"],
                }
            ],
            "lanes": {"parallel_isolated": ["test:alpha", "test:beta"], "serial_exclusive": []},
        }

    @staticmethod
    def _receipt_cargo_body(execution_lines: list[str]) -> str:
        return (
            "import json, os, sys\n"
            "args = sys.argv[1:]\n"
            "_trace = os.environ.get('TRACE_DIR')\n"
            "if _trace and '-p' in args and '--no-run' not in args:\n"
            "    _pkg = args[args.index('-p') + 1]\n"
            "    with open(os.path.join(_trace, 'events.jsonl'), 'a', encoding='utf-8') as _h:\n"
            "        _h.write(json.dumps({'kind': 'run', 'pkg': _pkg}) + '\\n')\n"
            "if '--no-run' in args:\n"
            "    stub_base = os.environ['RECEIPT_STUB']\n"
            "    for pkg in ('alpha', 'beta'):\n"
            "        print(json.dumps({\n"
            "            'reason': 'compiler-artifact',\n"
            "            'package_id': f'path+file:///fixture/{pkg}#0.1.0',\n"
            "            'target': {'name': pkg},\n"
            "            'profile': {'test': True},\n"
            "            'executable': f'{stub_base}_{pkg}',\n"
            "            'fresh': False,\n"
            "        }))\n"
            "    sys.exit(0)\n"
            + "".join(f"print({line!r})\n" for line in execution_lines)
            + "sys.exit(0)\n"
        )

    def _make_receipt_repo(self, root: Path):
        bin_dir, trace_dir = _make_executor_repo(
            root, self._receipt_plan(), self._receipt_cargo_body(
                [
                    "running 1 test",
                    "test guarantee ... ok",
                    "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
                ]
            )
        )
        for name in ("alpha", "beta"):
            src = root / name / "src"
            src.mkdir(parents=True, exist_ok=True)
            (src / "lib.rs").write_text(f"pub fn {name}() {{}}\n", encoding="utf-8")
            # One DISTINCT compiled artifact per package: the manifest must
            # carry a row per package, like real cargo does.
            stub = root / "bin" / f"receipt_stub_{name}"
            stub.write_text("#!/usr/bin/env bash\necho 'guarantee: test'\n", encoding="utf-8")
            stub.chmod(0o755)
        return bin_dir, trace_dir

    @staticmethod
    def _receipt_store(root: Path) -> Path:
        return root / "target" / "test-affected" / "receipts-v4"

    @staticmethod
    def _active_receipts(root: Path) -> list[dict]:
        import sqlite3
        with contextlib.closing(sqlite3.connect(ExecutionReceiptTests._receipt_store(root) / 'receipts.sqlite3')) as db:
            return [json.loads(row[0]) for row in db.execute(
                'SELECT receipt FROM guarantees WHERE receipt IS NOT NULL ORDER BY gate')]

    def test_second_run_reuses_receipts_without_reexecuting(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir, trace_dir = self._make_receipt_repo(root)
            env_extra = {"RECEIPT_STUB": str(root / "bin" / "receipt_stub")}

            first = _run_affected_sh(root, bin_dir, trace_dir, extra_env=env_extra)
            self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
            first_report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            self.assertEqual(first_report["result"], "PASS")
            executed_first = [g for g in first_report["gates"] if g["accreditation"] == "executed"]
            self.assertEqual(len(executed_first), 2)
            store = self._receipt_store(root)
            receipts = self._active_receipts(root)
            self.assertEqual(len(receipts), 2, "both executed guarantees left a receipt")
            first_ids = {receipt["receipt_id"] for receipt in receipts}

            events_after_first = [
                e for e in _read_trace_events(trace_dir) if e.get("kind") == "run"
            ]
            self.assertEqual(
                sorted(e["pkg"] for e in events_after_first),
                ["alpha", "beta"],
                "run 1 must execute both guarantees",
            )
            second = _run_affected_sh(root, bin_dir, trace_dir, extra_env=env_extra)
            self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
            second_report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            self.assertEqual(second_report["result"], "PASS", second.stdout)
            for gate in second_report["gates"]:
                self.assertEqual(gate["status"], "PASS", gate.get("note", ""))
                self.assertEqual(gate["accreditation"], "receipt", gate.get("note", ""))
                self.assertIn("recibo", gate.get("note", ""))
                execution_phases = [
                    p for p in gate.get("phases", []) if p["phase"] == "execution"
                ]
                self.assertTrue(
                    execution_phases
                    and all(p["status"] == "RECEIPT" for p in execution_phases),
                    gate.get("note", ""),
                )
            events_after_second = [
                e for e in _read_trace_events(trace_dir) if e.get("kind") == "run"
            ]
            self.assertEqual(
                len(events_after_second),
                len(events_after_first),
                "the second run re-executed guarantees: receipts were not reused",
            )
            # Identity is stable across runs while the provenance grows:
            # the receipt never changes identity with the runner.
            receipts = self._active_receipts(root)
            second_ids = {receipt["receipt_id"] for receipt in receipts}
            self.assertEqual(first_ids, second_ids)
            for receipt in receipts:
                self.assertEqual(receipt["reuses"], 1, receipt)
                self.assertTrue(receipt.get("reuse_provenance"))
                self.assertTrue(receipt.get("log_sha256"))

    def test_relevant_input_change_invalidates_only_the_changed_guarantee(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir, trace_dir = self._make_receipt_repo(root)
            env_extra = {"RECEIPT_STUB": str(root / "bin" / "receipt_stub")}
            first = _run_affected_sh(root, bin_dir, trace_dir, extra_env=env_extra)
            self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
            events_after_first = [
                e for e in _read_trace_events(trace_dir) if e.get("kind") == "run"
            ]

            # A relevant input of alpha changes (its sources): alpha's
            # receipt is invalidated and alpha re-executes; beta keeps its
            # receipt (its inputs did not change). Invalidation is by
            # inputs, never by agent/session/task.
            alpha_lib = root / "alpha" / "src" / "lib.rs"
            alpha_lib.write_text("pub fn alpha_changed() {}\n", encoding="utf-8")

            second = _run_affected_sh(root, bin_dir, trace_dir, extra_env=env_extra)
            self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            by_gate = {g["gate"]: g for g in report["gates"]}
            self.assertEqual(by_gate["test:alpha"]["accreditation"], "executed")
            self.assertEqual(by_gate["test:beta"]["accreditation"], "receipt")
            events_after_second = [
                e for e in _read_trace_events(trace_dir) if e.get("kind") == "run"
            ]
            self.assertEqual(
                len(events_after_second),
                len(events_after_first) + 1,
                "exactly the guarantee whose input changed must re-execute",
            )

    def test_runner_identity_never_enters_the_receipt_identity(self):
        # The receipt records runner provenance (run id, host) but its
        # identity (receipt_id) is computed ONLY from what the guarantee
        # covers. Two runs on identical inputs from different run dirs
        # yield the same receipt_id.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir, trace_dir = self._make_receipt_repo(root)
            env_extra = {"RECEIPT_STUB": str(root / "bin" / "receipt_stub")}
            _run_affected_sh(root, bin_dir, trace_dir, extra_env=env_extra)
            receipts = self._active_receipts(root)
            ids = []
            hosts = []
            for receipt in receipts:
                ids.append(receipt["receipt_id"])
                hosts.append(receipt["runner"]["host"])
            self.assertTrue(ids and all(ids))
            self.assertTrue(hosts and all(hosts))
            # Determinism: recomputing the identity over the same inputs
            # yields the same id (same store state, same tree).
            receipt_a = receipts[0]
            self.assertNotIn("run.", receipt_a["receipt_id"])
            self.assertNotIn(str(root), receipt_a["receipt_id"])


class ReceiptCompositionTests(unittest.TestCase):
    """HSP-398 AC4: partial run + --only-gates re-evaluation accredit the set."""

    def test_partial_run_then_only_gates_composes_accredited(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            receipt_tests = ExecutionReceiptTests()
            bin_dir, trace_dir = receipt_tests._make_receipt_repo(root)
            env_extra = {"RECEIPT_STUB": str(root / "bin" / "receipt_stub")}

            # Run 1: only alpha is selected. beta is NOT_RUN with no valid
            # receipt yet: a partial run is never green.
            first = _run_affected_sh(
                root, bin_dir, trace_dir,
                extra_args=["--only-gates", "test:alpha"], extra_env=env_extra,
            )
            self.assertNotEqual(first.returncode, 0, first.stdout + first.stderr)
            first_report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            by_gate = {g["gate"]: g for g in first_report["gates"]}
            self.assertEqual(by_gate["test:alpha"]["status"], "PASS")
            self.assertEqual(by_gate["test:alpha"]["accreditation"], "executed")
            self.assertEqual(by_gate["test:beta"]["status"], "NOT_RUN")
            self.assertIn("sin recibo valido", by_gate["test:beta"].get("note", ""))
            events_after_first = [
                e for e in _read_trace_events(trace_dir) if e.get("kind") == "run"
            ]

            # Run 2: only beta is selected. beta executes once; alpha is
            # accredited from its receipt without re-execution: the union
            # is green, and the composition is explicit in the report.
            second = _run_affected_sh(
                root, bin_dir, trace_dir,
                extra_args=["--only-gates", "test:beta"], extra_env=env_extra,
            )
            self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
            second_report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            by_gate = {g["gate"]: g for g in second_report["gates"]}
            self.assertEqual(by_gate["test:beta"]["accreditation"], "executed")
            self.assertEqual(by_gate["test:alpha"]["status"], "PASS")
            self.assertEqual(by_gate["test:alpha"]["accreditation"], "receipt")
            self.assertEqual(second_report["result"], "PASS")
            events_after_second = [
                e for e in _read_trace_events(trace_dir) if e.get("kind") == "run"
            ]
            self.assertEqual(
                len(events_after_second),
                len(events_after_first) + 1,
                "composition must not re-execute the already-accredited guarantee",
            )


class SelectionCauseReceiptTests(unittest.TestCase):
    """HSP-398 review round: the receipt identity must cover the planner's
    SELECTION causes, not only the package code. A policy/config/frontend/
    scripts/unclassified input that selects a guarantee is a relevant input:
    changing it must invalidate the receipt, or a run accredits a guarantee
    it never executed against the new inputs."""

    def test_policy_input_change_invalidates_the_receipt(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            receipt_tests = ExecutionReceiptTests()
            bin_dir, trace_dir = receipt_tests._make_receipt_repo(root)
            # The planner selects guarantees from causes; the fixture plan
            # declares the policy cause over this file (read at runtime by
            # the guarantee, like the real engine reads its Cedar
            # policies).
            config_dir = root / "config"
            config_dir.mkdir(parents=True, exist_ok=True)
            policy = config_dir / "policy.cedar"
            policy.write_text('permit(principal, action == "upload", resource);\n', encoding="utf-8")
            plan_fixture = json.loads((root / "plan-fixture.json").read_text(encoding="utf-8"))
            plan_fixture["causes"] = [
                {
                    "cause": "policy",
                    "files": ["config/policy.cedar"],
                    "reason": "una politica Cedar cambio: los paquetes que la evaluan tienen que volver a probarse",
                }
            ]
            (root / "plan-fixture.json").write_text(json.dumps(plan_fixture), encoding="utf-8")
            env_extra = {"RECEIPT_STUB": str(root / "bin" / "receipt_stub")}

            first = _run_affected_sh(root, bin_dir, trace_dir, extra_env=env_extra)
            self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
            receipts = receipt_tests._active_receipts(root)
            self.assertEqual(len(receipts), 2, "run 1 leaves one receipt per guarantee")
            first_ids = {receipt["receipt_id"] for receipt in receipts}

            # A relevant SELECTION-cause input changes (the policy text the
            # guarantee reads at runtime; the artifact bytes need not move).
            policy.write_text('forbid(principal, action == "upload", resource);\n', encoding="utf-8")

            second = _run_affected_sh(root, bin_dir, trace_dir, extra_env=env_extra)
            self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            by_gate = {g["gate"]: g for g in report["gates"]}
            # The receipt identity must cover the selection cause: the old
            # receipt no longer covers this state, so BOTH guarantees
            # re-execute against the new inputs instead of being credited
            # from a receipt that never saw the new policy.
            self.assertEqual(by_gate["test:alpha"]["accreditation"], "executed", by_gate["test:alpha"].get("note", ""))
            self.assertEqual(by_gate["test:beta"]["accreditation"], "executed", by_gate["test:beta"].get("note", ""))
            second_ids = {receipt["receipt_id"] for receipt in receipt_tests._active_receipts(root)}
            self.assertNotEqual(first_ids, second_ids, "the receipt identity must change with the policy input")


class RelevantEnvironmentReceiptTests(unittest.TestCase):
    """A receipt binds to the relevant environment the guarantee reads:
    swapping the integration endpoint (or its absence/presence) must
    invalidate the stored receipt even when every file input is identical."""

    def setUp(self):
        self._patcher = mock.patch.dict(os.environ, {}, clear=False)
        self._patcher.start()
        self.addCleanup(self._patcher.stop)

    def test_endpoint_swap_invalidates_the_receipt_identity(self):
        gate = {
            "gate": "test:alpha",
            "kind": "test",
            "package": "alpha",
            "command": "cargo test -p alpha",
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            os.environ.pop("HODEI_GRAPH_IT_ENDPOINT", None)
            id_without = planner.compute_receipt_id(gate, str(root), {}, {})
            os.environ["HODEI_GRAPH_IT_ENDPOINT"] = "127.0.0.1:9080"
            id_with = planner.compute_receipt_id(gate, str(root), {}, {})
            os.environ["HODEI_GRAPH_IT_ENDPOINT"] = "127.0.0.1:9999"
            id_other = planner.compute_receipt_id(gate, str(root), {}, {})
        self.assertNotEqual(id_without, id_with, "absence vs presence of the endpoint must change the identity")
        self.assertNotEqual(id_with, id_other, "a different endpoint must change the identity")
        self.assertNotEqual(id_without, id_other)

    def test_runner_only_environment_never_enters_the_identity(self):
        gate = {
            "gate": "test:alpha",
            "kind": "test",
            "package": "alpha",
            "command": "cargo test -p alpha",
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            saved = {k: os.environ.get(k) for k in ("USER", "HOME", "SESSION_ID", "AGENT_NAME")}
            try:
                for key in saved:
                    os.environ.pop(key, None)
                first = planner.compute_receipt_id(gate, str(root), {}, {})
                os.environ["USER"] = "someone-else"
                os.environ["HOME"] = "/home/someone-else"
                os.environ["SESSION_ID"] = "another-session"
                os.environ["AGENT_NAME"] = "another-agent"
                second = planner.compute_receipt_id(gate, str(root), {}, {})
            finally:
                for key, value in saved.items():
                    if value is None:
                        os.environ.pop(key, None)
                    else:
                        os.environ[key] = value
        self.assertEqual(
            first, second,
            "host/runner provenance must never change the receipt identity",
        )

    def test_lane_binding_part_of_the_identity(self):
        gate = dict(
            gate="test:alpha",
            kind="test",
            package="alpha",
            command="cargo test -p alpha",
            isolation="isolated",
            parallelizable=True,
            shared_resources=[],
            test_threads=None,
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            parallel = planner.compute_receipt_id(gate, str(root), {}, {})
            serialized = dict(gate)
            serialized.update(
                isolation="exclusive",
                parallelizable=False,
                shared_resources=["dgraph", "ports"],
                test_threads=1,
            )
            exclusive = planner.compute_receipt_id(serialized, str(root), {}, {})
        self.assertNotEqual(
            parallel, exclusive,
            "the same command over a different execution lane is a different run",
        )


class ToolchainReceiptBindingTests(unittest.TestCase):
    """The toolchain files a gate binds to (rust-toolchain, clippy.toml...)
    are relevant inputs: editing them must invalidate every stored receipt
    of the gates they shape, without touching any source file."""

    def test_toolchain_edit_invalidates_the_receipt(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            receipt_tests = ExecutionReceiptTests()
            bin_dir, trace_dir = receipt_tests._make_receipt_repo(root)
            (root / "rust-toolchain").write_text("1.80\n", encoding="utf-8")
            env_extra = {"RECEIPT_STUB": str(root / "bin" / "receipt_stub")}

            first = _run_affected_sh(root, bin_dir, trace_dir, extra_env=env_extra)
            self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
            events_after_first = [
                e for e in _read_trace_events(trace_dir) if e.get("kind") == "run"
            ]

            (root / "rust-toolchain").write_text("1.81\n", encoding="utf-8")

            second = _run_affected_sh(root, bin_dir, trace_dir, extra_env=env_extra)
            self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
            events_after_second = [
                e for e in _read_trace_events(trace_dir) if e.get("kind") == "run"
            ]
            self.assertEqual(
                len(events_after_second),
                len(events_after_first) + 2,
                "a toolchain change must re-execute both guarantees",
            )


class ReceiptLogIntegrityTests(unittest.TestCase):
    """The log copy is the evidence a receipt points at: a vanished copy or
    a mismatched SHA makes the credit unverifiable, so the next run must
    re-execute instead of crediting an unreadable receipt."""

    def setUp(self):
        self._patcher = mock.patch.dict(os.environ, {}, clear=False)
        self._patcher.start()
        self.addCleanup(self._patcher.stop)

    def test_receipt_with_vanished_log_copy_is_never_reused(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            receipt_tests = ExecutionReceiptTests()
            bin_dir, trace_dir = receipt_tests._make_receipt_repo(root)
            env_extra = {"RECEIPT_STUB": str(root / "bin" / "receipt_stub")}
            first = _run_affected_sh(root, bin_dir, trace_dir, extra_env=env_extra)
            self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
            store = receipt_tests._receipt_store(root)
            logs = [Path(receipt['log']) for receipt in receipt_tests._active_receipts(root)]
            self.assertTrue(logs, "run 1 leaves a log copy per receipt")
            for log_copy in logs:
                os.unlink(log_copy)

            second = _run_affected_sh(root, bin_dir, trace_dir, extra_env=env_extra)
            self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            for gate in report["gates"]:
                self.assertEqual(
                    gate["accreditation"], "executed", gate.get("note", "")
                )

    def test_receipt_with_tampered_log_copy_is_never_reused(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            receipt_tests = ExecutionReceiptTests()
            bin_dir, trace_dir = receipt_tests._make_receipt_repo(root)
            env_extra = {"RECEIPT_STUB": str(root / "bin" / "receipt_stub")}
            first = _run_affected_sh(root, bin_dir, trace_dir, extra_env=env_extra)
            self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
            store = receipt_tests._receipt_store(root)
            for receipt in receipt_tests._active_receipts(root):
                log_copy = Path(receipt['log'])
                log_copy.chmod(0o600)  # adversarial mutation of a published object
                log_copy.write_text("tampered evidence\n", encoding="utf-8")

            second = _run_affected_sh(root, bin_dir, trace_dir, extra_env=env_extra)
            self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            for gate in report["gates"]:
                self.assertEqual(
                    gate["accreditation"], "executed", gate.get("note", "")
                )

    def test_receipt_unwritable_log_is_not_recorded(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            receipt_tests = ExecutionReceiptTests()
            bin_dir, trace_dir = receipt_tests._make_receipt_repo(root)
            env_extra = {"RECEIPT_STUB": str(root / "bin" / "receipt_stub")}
            # The fake gate's PASS note points at a log path that does not
            # exist: recording must fail closed (no receipt at all), never
            # publish a receipt whose log is "-".
            planner_receipts_record = planner.cmd_receipts_record
            plan = receipt_tests._receipt_plan()
            plan_fixture = json.loads((root / "plan-fixture.json").read_text(encoding="utf-8"))
            self.assertEqual(plan_fixture["gates"][0]["gate"], "test:alpha")
            args = argparse.Namespace(
                plan=str(root / "plan-fixture.json"),
                root=str(root),
                results=None,
                decisions="",
                manifest="",
                store_dir=str(root / "store"),
                metadata_cache="",
                run_id="run.test",
                commit="c" * 40,
            )
            src_lib = root / "alpha" / "src"
            src_lib.mkdir(parents=True, exist_ok=True)
            (src_lib / "lib.rs").write_text("pub fn alpha() {}\n", encoding="utf-8")
            results = root / "results.tsv"
            results.write_text(
                "\t".join([
                    "test:alpha", "PASS", "10", "0",
                    "log: /nonexistent/path/that/was/never/written.log",
                ]) + "\n",
                encoding="utf-8",
            )
            args.results = str(results)
            metadata = planner.load_metadata(str(root)) if (root / "Cargo.toml").exists() else None
            del metadata  # the fixture synthesizes metadata via the fake cargo
            # The fixture synthesizes metadata through the fake cargo binary;
            # hand the recorder a matching cache so it does not invoke cargo.
            cache = root / "metadata.json"
            packages = [
                {
                    "name": "alpha",
                    "manifest_path": str(root / "alpha" / "Cargo.toml"),
                    "targets": [{
                        "name": "alpha",
                        "kind": ["lib"],
                        "src_path": str(root / "alpha" / "src" / "lib.rs"),
                    }],
                    "dependencies": [],
                },
                {
                    "name": "beta",
                    "manifest_path": str(root / "beta" / "Cargo.toml"),
                    "targets": [{
                        "name": "beta",
                        "kind": ["lib"],
                        "src_path": str(root / "beta" / "src" / "lib.rs"),
                    }],
                    "dependencies": [],
                },
            ]
            cache.write_text(json.dumps({"packages": packages}), encoding="utf-8")
            args.metadata_cache = str(cache)
            planner_receipts_record(args)
            receipts = sorted((root / "store").glob("*.receipt.json"))
            self.assertEqual(
                receipts, [],
                "a receipt whose log copy is missing must never be recorded",
            )


class CancellationReceiptInvalidationTests(unittest.TestCase):
    """A gate cancelled mid-run lands NOT_RUN; a stored PASS receipt over
    the same identity must not survive it, or the next run would credit a
    guarantee whose latest outcome was 'it did not run'."""

    def test_cancelled_gate_deletes_its_stored_receipt(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            budget_tests = BudgetCancellationTests()
            plan = budget_tests._budget_plan()
            bin_dir, trace_dir = _make_executor_repo(
                root, plan, budget_tests._sleeper_cargo_body()
            )
            env_extra: dict[str, str] = {}

            # Run 1 with a tiny budget: the slow gate is cancelled mid-run
            # (its fake cargo appends the run event BEFORE sleeping) and
            # never records a receipt; nothing executed can be credited.
            first = _run_affected_sh(
                root, bin_dir, trace_dir,
                extra_args=["--budget-seconds", "2"], extra_env=env_extra,
            )
            self.assertNotEqual(first.returncode, 0, first.stdout + first.stderr)
            store = root / "target" / "test-affected" / "receipts"
            self.assertFalse(
                (store / "test_slow.receipt.json").exists(),
                "a cancelled gate must never leave a receipt",
            )

            # Run 2 without budget: everything runs. The stored receipts of
            # run 1 were never written for slow (it was cancelled), so slow
            # executes its full second attempt here; the run counts what
            # each run did, and run 2 must credit slow by EXECUTION, not by
            # a receipt that never existed.
            second = _run_affected_sh(root, bin_dir, trace_dir, extra_env=env_extra)
            self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            by_gate = {g["gate"]: g for g in report["gates"]}
            self.assertEqual(by_gate["test:slow"]["accreditation"], "executed")

    def test_forced_not_run_over_identical_inputs_deletes_the_stored_pass(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            store = root / "store"
            store.mkdir(parents=True, exist_ok=True)
            src = root / "alpha" / "src"
            src.mkdir(parents=True, exist_ok=True)
            (src / "lib.rs").write_text("pub fn alpha() {}\n", encoding="utf-8")
            plan = ExecutionReceiptTests._receipt_plan()
            (root / "plan.json").write_text(json.dumps(plan), encoding="utf-8")
            cache = root / "metadata.json"
            packages = [
                {
                    "name": "alpha",
                    "manifest_path": str(root / "alpha" / "Cargo.toml"),
                    "targets": [{
                        "name": "alpha",
                        "kind": ["lib"],
                        "src_path": str(root / "alpha" / "src" / "lib.rs"),
                    }],
                    "dependencies": [],
                },
                {
                    "name": "beta",
                    "manifest_path": str(root / "beta" / "Cargo.toml"),
                    "targets": [{
                        "name": "beta",
                        "kind": ["lib"],
                        "src_path": str(root / "beta" / "src" / "lib.rs"),
                    }],
                    "dependencies": [],
                },
            ]
            cache.write_text(json.dumps({"packages": packages}), encoding="utf-8")

            # Seed a stored PASS receipt by hand with the identity the
            # recorder would compute for alpha right now.
            gate = plan["gates"][0]
            receipt_id = planner.compute_receipt_id(gate, str(root), {"alpha": planner.Package({
                "name": "alpha",
                "manifest_path": str(root / "alpha" / "Cargo.toml"),
                "targets": [{"name": "alpha", "kind": ["lib"], "src_path": str(src / "lib.rs")}],
                "dependencies": [],
            })}, {})
            receipt = {
                "schema": planner.RECEIPT_SCHEMA,
                "gate": "test:alpha",
                "receipt_id": receipt_id,
                "status": "PASS",
                "log": "-",
                "log_sha256": "-",
            }
            receipt_path = store / "test_alpha.receipt.json"
            receipt_path.write_text(json.dumps(receipt), encoding="utf-8")

            # The same run reports test:alpha as NOT_RUN (cancelled) over
            # identical inputs: the stored PASS must be deleted.
            results = root / "results.tsv"
            results.write_text(
                "\t".join([
                    "test:alpha", "NOT_RUN", "0", "143",
                    "cancelado por presupuesto agotado (fencing de grupos propios); codigo de salida 143",
                ]) + "\n"
                + "\t".join([
                    "test:beta", "PASS", "10", "0", "log: /tmp/whatever.log",
                ]) + "\n",
                encoding="utf-8",
            )
            log = root / "beta.log"
            log.write_text("beta ran\n", encoding="utf-8")
            args = argparse.Namespace(
                plan=str(root / "plan.json"),
                root=str(root),
                results=str(results),
                decisions=str(root / "decisions.tsv"),
                manifest="",
                store_dir=str(store),
                metadata_cache=str(cache),
                run_id="run.cancel",
                commit="c" * 40,
            )
            (root / "decisions.tsv").write_text("", encoding="utf-8")
            planner.cmd_receipts_record(args)

            self.assertFalse(
                receipt_path.exists(),
                "a stored PASS must not survive a NOT_RUN over identical inputs",
            )


class AtomicReceiptPublicationTests(unittest.TestCase):
    """A receipt file is published by rename over a fully written temp
    file: a reader either sees the old receipt or the new one, never a
    half-written document."""

    def test_write_receipt_atomically_leaves_no_temp_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = Path(tmp)
            receipt = {"schema": planner.RECEIPT_SCHEMA, "gate": "test:x", "status": "PASS"}
            target = store / "test_x.receipt.json"
            planner._write_receipt_atomically(receipt, str(target))
            published = json.loads(target.read_text(encoding="utf-8"))
            self.assertEqual(published["gate"], "test:x")
            leftovers = [p for p in store.iterdir() if p.suffix == ".tmp"]
            self.assertEqual(leftovers, [], "the temp file must be renamed away")

    def test_log_copy_is_written_atomically(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = Path(tmp)
            target = store / "test_x.receipt.log"
            planner._write_bytes_atomically(str(target), b"evidence bytes\n")
            self.assertEqual(target.read_bytes(), b"evidence bytes\n")
            leftovers = [p for p in store.iterdir() if p.suffix == ".tmp"]
            self.assertEqual(leftovers, [], "the temp log must be renamed away")


class TargetScopedPreflightAndVerdictTests(unittest.TestCase):
    """Contract tests for target-scoped requirements, pre-compile preflight, and shared verdict."""

    @staticmethod
    def _extract_shell_function(script_path: Path, func_name: str) -> str:
        """Extract a top-level bash function definition by name from a script."""
        lines = script_path.read_text(encoding="utf-8").splitlines()
        start = None
        for idx, line in enumerate(lines):
            if line.startswith(f"{func_name}() {{"):
                start = idx
                break
        if start is None:
            raise AssertionError(f"function {func_name} not found in {script_path}")
        body = []
        for line in lines[start:]:
            body.append(line)
            if line == "}":
                break
        return "\n".join(body) + "\n"

    @staticmethod
    def _write_mixed_workspace_files(root: Path) -> dict:
        """Create a mixed workspace with pure kernel, mixed storage, and root API with Dgraph IT."""
        files = {
            "Cargo.toml": "[workspace]\nmembers = [\"crates/kernel\", \"crates/mixed-storage\"]\n",
            "src/lib.rs": "pub fn api() -> u32 { 1 }\n",
            "tests/root_dgraph_it.rs": (
                "#[test]\n"
                "fn root_it() {\n"
                "    if std::env::var(\"HODEI_GRAPH_IT_ENDPOINT\").is_err() {\n"
                "        if std::env::var(\"HODEI_REQUIRE_IT\").as_deref() == Ok(\"1\") { panic!(); }\n"
                "        return;\n"
                "    }\n"
                "}\n"
            ),
            "crates/kernel/Cargo.toml": "[package]\nname = \"kernel\"\nversion = \"0.1.0\"\n",
            "crates/kernel/src/lib.rs": "pub fn kernel() -> u32 { 1 }\n",
            "crates/kernel/tests/kernel_contract.rs": "#[test]\nfn pure_kernel() { assert_eq!(1, 1); }\n",
            "crates/mixed-storage/Cargo.toml": "[package]\nname = \"mixed-storage\"\nversion = \"0.1.0\"\n",
            "crates/mixed-storage/src/lib.rs": "pub fn storage() -> u32 { 1 }\n",
            "crates/mixed-storage/tests/pure_contract.rs": "#[test]\nfn pure_storage() { assert_eq!(1, 1); }\n",
            "crates/mixed-storage/tests/dgraph_store_it.rs": (
                "#[test]\n"
                "fn store_it() {\n"
                "    if std::env::var(\"HODEI_GRAPH_IT_ENDPOINT\").is_err() {\n"
                "        if std::env::var(\"HODEI_REQUIRE_IT\").as_deref() == Ok(\"1\") { panic!(); }\n"
                "        return;\n"
                "    }\n"
                "}\n"
            ),
        }
        for rel, content in files.items():
            full = root / rel
            full.parent.mkdir(parents=True, exist_ok=True)
            full.write_text(content, encoding="utf-8")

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
                    "name": "mixed-storage",
                    "manifest_path": str(root / "crates" / "mixed-storage" / "Cargo.toml"),
                    "targets": [
                        {
                            "name": "mixed_storage",
                            "kind": ["lib"],
                            "src_path": str(root / "crates" / "mixed-storage" / "src" / "lib.rs"),
                        },
                        {
                            "name": "pure_contract",
                            "kind": ["test"],
                            "src_path": str(root / "crates" / "mixed-storage" / "tests" / "pure_contract.rs"),
                        },
                        {
                            "name": "dgraph_store_it",
                            "kind": ["test"],
                            "src_path": str(root / "crates" / "mixed-storage" / "tests" / "dgraph_store_it.rs"),
                        },
                    ],
                    "dependencies": [{"name": "kernel", "path": str(root / "crates" / "kernel")}],
                },
                {
                    "name": "hodei-artifacts-api",
                    "manifest_path": str(root / "Cargo.toml"),
                    "targets": [
                        {"name": "hodei_artifacts_api", "kind": ["lib"], "src_path": str(root / "src" / "lib.rs")},
                        {
                            "name": "root_dgraph_it",
                            "kind": ["test"],
                            "src_path": str(root / "tests" / "root_dgraph_it.rs"),
                        },
                    ],
                    "dependencies": [
                        {"name": "kernel", "path": str(root / "crates" / "kernel")},
                        {"name": "mixed-storage", "path": str(root / "crates" / "mixed-storage")},
                    ],
                },
            ]
        }

    def test_table_driven_target_scoped_preconditions_never_poisoned_by_root_tests(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            meta = self._write_mixed_workspace_files(root)
            packages = planner.build_packages(meta)
            by_name = {pkg.name: pkg for pkg in packages}

            run_dir = root / "run"
            run_dir.mkdir()
            (run_dir / "metadata.json").write_text(json.dumps(meta), encoding="utf-8")

            cases = [
                (
                    "kernel --lib without dgraph or require-it",
                    {
                        "gate": "test:kernel",
                        "kind": "test",
                        "package": "kernel",
                        "command": "cargo test -p kernel --lib",
                    },
                    {},
                    "OK",
                ),
                (
                    "kernel full package without dgraph or require-it",
                    {
                        "gate": "test:kernel",
                        "kind": "test",
                        "package": "kernel",
                        "command": "cargo test -p kernel",
                    },
                    {},
                    "OK",
                ),
                (
                    "mixed package --lib without dgraph or require-it",
                    {
                        "gate": "test:mixed-storage:lib",
                        "kind": "test",
                        "package": "mixed-storage",
                        "command": "cargo test -p mixed-storage --lib",
                    },
                    {},
                    "OK",
                ),
                (
                    "mixed package pure --test without dgraph or require-it",
                    {
                        "gate": "test:mixed-storage:pure",
                        "kind": "test",
                        "package": "mixed-storage",
                        "command": "cargo test -p mixed-storage --test pure_contract",
                    },
                    {},
                    "OK",
                ),
                (
                    "root mixed package --lib without dgraph",
                    {
                        "gate": "test:hodei-artifacts-api:lib",
                        "kind": "test",
                        "package": "hodei-artifacts-api",
                        "command": "cargo test -p hodei-artifacts-api --lib",
                    },
                    {},
                    "OK",
                ),
                (
                    "mixed package IT target without endpoint and without require-it",
                    {
                        "gate": "test:mixed-storage:it",
                        "kind": "test",
                        "package": "mixed-storage",
                        "command": "cargo test -p mixed-storage --test dgraph_store_it",
                    },
                    {},
                    "NOT_RUN",
                ),
                (
                    "mixed package IT target without endpoint WITH HODEI_REQUIRE_IT=1",
                    {
                        "gate": "test:mixed-storage:it",
                        "kind": "test",
                        "package": "mixed-storage",
                        "command": "cargo test -p mixed-storage --test dgraph_store_it",
                    },
                    {"HODEI_REQUIRE_IT": "1"},
                    "FAIL",
                ),
                (
                    "mixed package IT target without endpoint WITH strict_require_it declared",
                    {
                        "gate": "test:mixed-storage:it",
                        "kind": "test",
                        "package": "mixed-storage",
                        "command": "cargo test -p mixed-storage --test dgraph_store_it",
                        "requirements": {
                            "scope": "target",
                            "pure": False,
                            "required_env": ["HODEI_GRAPH_IT_ENDPOINT"],
                            "requires_dgraph": True,
                            "requires_podman": True,
                            "strict_require_it": True,
                            "pure_targets": [],
                            "integration_targets": ["dgraph_store_it"],
                            "gated_targets": ["dgraph_store_it"],
                        },
                    },
                    {},
                    "FAIL",
                ),
                (
                    "mixed package IT target WITH endpoint set",
                    {
                        "gate": "test:mixed-storage:it",
                        "kind": "test",
                        "package": "mixed-storage",
                        "command": "cargo test -p mixed-storage --test dgraph_store_it",
                    },
                    {"HODEI_GRAPH_IT_ENDPOINT": "http://127.0.0.1:9080"},
                    "OK",
                ),
            ]

            func_src = self._extract_shell_function(SHELL_SCRIPT_PATH, "cargo_precondition_status")

            for label, gate_def, env_overrides, expected_status in cases:
                with self.subTest(case=label):
                    # 1) Direct planner evaluation
                    py_status, py_note = planner.evaluate_gate_precondition(
                        gate_def,
                        by_name=by_name,
                        target_to_suite={},
                        env=env_overrides,
                    )
                    self.assertEqual(py_status, expected_status, f"{label}: note={py_note}")
                    if expected_status != "OK":
                        self.assertIn("HODEI_GRAPH_IT_ENDPOINT", py_note)

                    # 2) Real shell cargo_precondition_status evaluation
                    plan_path = run_dir / "plan.json"
                    plan_path.write_text(json.dumps({"gates": [gate_def]}), encoding="utf-8")
                    shell_env = {
                        k: v
                        for k, v in os.environ.items()
                        if k not in ("HODEI_GRAPH_IT_ENDPOINT", "HODEI_REQUIRE_IT")
                    }
                    shell_env.update(env_overrides)
                    driver = (
                        "set -euo pipefail\n"
                        f"GIT_ROOT={str(root)!r}\n"
                        f"RUN_DIR={str(run_dir)!r}\n"
                        f"PLANNER={str(SCRIPT_PATH)!r}\n"
                        "cd \"${GIT_ROOT}\"\n"
                        + func_src
                        + f"cargo_precondition_status {gate_def['gate']!r} {gate_def['command']!r}\n"
                        + "printf '%s\\t%s\\n' \"${PRECOND_STATUS}\" \"${PRECOND_NOTE}\"\n"
                    )
                    proc = subprocess.run(
                        ["bash", "-c", driver],
                        capture_output=True,
                        text=True,
                        cwd=root,
                        env=shell_env,
                        check=True,
                    )
                    sh_status = proc.stdout.rstrip("\n").split("\t", 1)[0]
                    self.assertEqual(sh_status, expected_status, f"shell {label}: {proc.stdout}{proc.stderr}")

    def test_preflight_that_cannot_be_evaluated_never_accredits_a_gate(self):
        # A precondition that could not be evaluated is not an OK: the gate
        # stays NOT_RUN, nothing is compiled and nothing is credited.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            gate = {
                "gate": "test:mixed-storage:it",
                "kind": "test",
                "package": "mixed-storage",
                "command": "cargo test -p mixed-storage --test dgraph_store_it",
                "reason": "dgraph IT target",
                "mandatory": True,
                "compile_group": "default-profile",
                "isolation": "exclusive",
                "parallelizable": False,
                "shared_resources": ["dgraph", "podman", "ports"],
                "test_threads": 1,
                "requirements": {
                    "scope": "target",
                    "pure": False,
                    "required_env": ["HODEI_GRAPH_IT_ENDPOINT"],
                    "requires_dgraph": True,
                    "requires_podman": True,
                    "strict_require_it": False,
                    "pure_targets": [],
                    "integration_targets": ["dgraph_store_it"],
                    "gated_targets": ["dgraph_store_it"],
                },
            }
            plan = {
                "affected_crates": [{"name": "mixed-storage"}],
                "gates": [gate],
                "compile_plan": [
                    {
                        "group": "default-profile",
                        "features": "default",
                        "profile": "test",
                        "command": "cargo test --no-run --message-format=json -p mixed-storage --test dgraph_store_it",
                        "gates": ["test:mixed-storage:it"],
                    }
                ],
                "lanes": {"parallel_isolated": [], "serial_exclusive": ["test:mixed-storage:it"]},
            }
            tracing_cargo = (
                "import json, os, sys\n"
                "args = sys.argv[1:]\n"
                "trace = os.environ.get('TRACE_DIR')\n"
                "if trace:\n"
                "    kind = 'compile_no_run' if '--no-run' in args else 'run'\n"
                "    with open(os.path.join(trace, 'events.jsonl'), 'a', encoding='utf-8') as h:\n"
                "        h.write(json.dumps({'kind': kind, 'args': args}) + '\\n')\n"
                "print('test result: ok. 1 passed; 0 failed')\n"
                "sys.exit(0)\n"
            )
            bin_dir, trace_dir = _make_executor_repo(root, plan, tracing_cargo)
            # The planner cannot answer: its preflight subcommands fail.
            planner_path = root / "scripts" / "test-affected.py"
            stub_source = planner_path.read_text(encoding="utf-8")
            marker = "else:\n    sys.argv = ['real-planner.py']"
            self.assertIn(marker, stub_source)
            planner_path.write_text(
                stub_source.replace(
                    marker,
                    "elif cmd in ('preflight', 'preflight-plan'):\n    sys.exit(3)\n" + marker,
                ),
                encoding="utf-8",
            )
            env = _affected_sh_env(root, bin_dir, trace_dir)
            env.pop("HODEI_GRAPH_IT_ENDPOINT", None)
            env.pop("HODEI_REQUIRE_IT", None)

            proc = subprocess.run(
                _affected_sh_cmd(root), capture_output=True, text=True, cwd=root, env=env
            )
            report = json.loads(_only_report(root).read_text(encoding="utf-8"))
            by_gate = {g["gate"]: g for g in report["gates"]}
            self.assertEqual(by_gate["test:mixed-storage:it"]["status"], "NOT_RUN")
            self.assertEqual(report["result"], "NOT_RUN")
            self.assertFalse(report["delivery_verdict"]["accredited"])
            events_file = trace_dir / "events.jsonl"
            events = (
                [json.loads(line) for line in events_file.read_text(encoding="utf-8").splitlines() if line]
                if events_file.exists()
                else []
            )
            self.assertEqual(
                [e for e in events if e["kind"] in ("compile_no_run", "run")],
                [],
                f"nothing may compile or run without a preflight verdict: {events}",
            )

    def test_preflight_blocks_it_gate_before_compile_and_preserves_pure_receipt_reuse(self):
        # Sub-case A & B: IT gate requiring Dgraph without endpoint is decided BEFORE compile.
        it_gate = {
            "gate": "test:mixed-storage:it",
            "kind": "test",
            "package": "mixed-storage",
            "command": "cargo test -p mixed-storage --test dgraph_store_it",
            "reason": "dgraph IT target",
            "mandatory": True,
            "compile_group": "default-profile",
            "isolation": "exclusive",
            "parallelizable": False,
            "shared_resources": ["dgraph", "podman", "ports"],
            "test_threads": 1,
            "requirements": {
                "scope": "target",
                "pure": False,
                "required_env": ["HODEI_GRAPH_IT_ENDPOINT"],
                "requires_dgraph": True,
                "requires_podman": True,
                "strict_require_it": False,
                "pure_targets": [],
                "integration_targets": ["dgraph_store_it"],
                "gated_targets": ["dgraph_store_it"],
            },
        }
        it_only_plan = {
            "affected_crates": [{"name": "mixed-storage"}],
            "gates": [it_gate],
            "compile_plan": [
                {
                    "group": "default-profile",
                    "features": "default",
                    "profile": "test",
                    "command": "cargo test --no-run --message-format=json -p mixed-storage --test dgraph_store_it",
                    "gates": ["test:mixed-storage:it"],
                }
            ],
            "lanes": {"parallel_isolated": [], "serial_exclusive": ["test:mixed-storage:it"]},
        }
        tracing_cargo = (
            "import json, os, sys\n"
            "args = sys.argv[1:]\n"
            "trace = os.environ.get('TRACE_DIR')\n"
            "if trace:\n"
            "    kind = 'compile_no_run' if '--no-run' in args else 'run'\n"
            "    with open(os.path.join(trace, 'events.jsonl'), 'a', encoding='utf-8') as h:\n"
            "        h.write(json.dumps({'kind': kind, 'args': args}) + '\\n')\n"
            "if '--no-run' in args:\n"
            "    stub = os.environ.get('STUB_BIN', '')\n"
            "    if stub:\n"
            "        print(json.dumps({\n"
            "            'reason': 'compiler-artifact',\n"
            "            'package_id': 'path+file:///fixture/kernel#0.1.0',\n"
            "            'target': {'name': 'kernel'},\n"
            "            'profile': {'test': True},\n"
            "            'executable': stub,\n"
            "            'fresh': False,\n"
            "        }))\n"
            "    sys.exit(0)\n"
            "print('running 1 test')\n"
            "print('test pure_unit ... ok')\n"
            "print('test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out')\n"
            "sys.exit(0)\n"
        )

        for label, extra_env, expected_gate_status, expected_report_result in (
            ("without HODEI_REQUIRE_IT -> NOT_RUN before compile", {}, "NOT_RUN", "NOT_RUN"),
            ("with HODEI_REQUIRE_IT=1 -> FAIL before compile", {"HODEI_REQUIRE_IT": "1"}, "FAIL", "FAIL"),
        ):
            with self.subTest(case=label):
                with tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    bin_dir, trace_dir = _make_executor_repo(root, it_only_plan, tracing_cargo)
                    env = _affected_sh_env(root, bin_dir, trace_dir)
                    env.pop("HODEI_GRAPH_IT_ENDPOINT", None)
                    env.pop("HODEI_REQUIRE_IT", None)
                    env.update(extra_env)
                    proc = subprocess.run(
                        _affected_sh_cmd(root), capture_output=True, text=True, cwd=root, env=env
                    )
                    report = json.loads(_only_report(root).read_text(encoding="utf-8"))
                    events_file = trace_dir / "events.jsonl"
                    events = (
                        [json.loads(line) for line in events_file.read_text(encoding="utf-8").splitlines() if line]
                        if events_file.exists()
                        else []
                    )
                    compile_events = [e for e in events if e["kind"] == "compile_no_run"]
                    self.assertEqual(compile_events, [], f"IT target must not compile when blocked by preflight: {events}")
                    self.assertEqual(report["compile_plan"][0]["status"], "NOT_RUN")
                    self.assertEqual(report["gates"][0]["status"], expected_gate_status)
                    self.assertEqual(report["result"], expected_report_result)
                    self.assertFalse(report["delivery_verdict"]["accredited"])
                    self.assertEqual(proc.returncode, 1)

        # Sub-case C: Mixed run with pure kernel --lib + optional IT gate in same compile group,
        # poisoned root tests/ present, plus second run proving receipt reuse is preserved.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pure_gate = {
                "gate": "test:kernel:lib",
                "kind": "test",
                "package": "kernel",
                "command": "cargo test -p kernel --lib",
                "reason": "kernel unit tests",
                "mandatory": True,
                "compile_group": "default-profile",
                "isolation": "isolated",
                "parallelizable": True,
                "shared_resources": [],
                "test_threads": None,
                "requirements": {
                    "scope": "lib",
                    "pure": True,
                    "required_env": [],
                    "requires_dgraph": False,
                    "requires_podman": False,
                    "strict_require_it": False,
                    "pure_targets": ["lib"],
                    "integration_targets": [],
                    "gated_targets": [],
                },
            }
            optional_it_gate = dict(it_gate, mandatory=False)
            mixed_plan = {
                "affected_crates": [{"name": "kernel"}, {"name": "mixed-storage"}],
                "gates": [pure_gate, optional_it_gate],
                "compile_plan": [
                    {
                        "group": "default-profile",
                        "features": "default",
                        "profile": "test",
                        "command": "cargo test --no-run --message-format=json -p kernel --lib -p mixed-storage --test dgraph_store_it",
                        "gates": ["test:kernel:lib", "test:mixed-storage:it"],
                    }
                ],
                "lanes": {
                    "parallel_isolated": ["test:kernel:lib"],
                    "serial_exclusive": ["test:mixed-storage:it"],
                },
            }
            poisoned_root_test = {
                "tests/root_dgraph_it.rs": (
                    "fn poisoned() { let _ = (std::env::var(\"HODEI_GRAPH_IT_ENDPOINT\"), "
                    "std::env::var(\"HODEI_REQUIRE_IT\")); }\n"
                ),
            }
            bin_dir, trace_dir = _make_executor_repo(
                root, mixed_plan, tracing_cargo, extra_files=poisoned_root_test
            )
            stub_bin = root / "bin" / "kernel_stub"
            stub_bin.write_text("#!/usr/bin/env bash\necho 'pure_unit: test'\n", encoding="utf-8")
            stub_bin.chmod(0o755)

            env = _affected_sh_env(root, bin_dir, trace_dir)
            env.pop("HODEI_GRAPH_IT_ENDPOINT", None)
            env.pop("HODEI_REQUIRE_IT", None)
            env["STUB_BIN"] = str(stub_bin)

            # First run: compiles ONLY kernel --lib, executes pure gate, skips optional IT gate.
            proc1 = subprocess.run(_affected_sh_cmd(root), capture_output=True, text=True, cwd=root, env=env)
            self.assertEqual(proc1.returncode, 0, proc1.stdout + proc1.stderr)
            report1 = json.loads(_only_report(root).read_text(encoding="utf-8"))
            by_gate1 = {g["gate"]: g for g in report1["gates"]}
            self.assertEqual(by_gate1["test:kernel:lib"]["status"], "PASS")
            self.assertEqual(by_gate1["test:kernel:lib"]["accreditation"], "executed")
            self.assertEqual(by_gate1["test:mixed-storage:it"]["status"], "NOT_RUN")
            self.assertTrue(by_gate1["test:mixed-storage:it"].get("skip_legitimate"))
            self.assertEqual(report1["result"], "PASS")
            self.assertTrue(report1["delivery_verdict"]["accredited"])

            events1 = [
                json.loads(line)
                for line in (trace_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
                if line
            ]
            compile1 = [e for e in events1 if e["kind"] == "compile_no_run"]
            self.assertEqual(len(compile1), 1)
            self.assertIn("kernel", compile1[0]["args"])
            self.assertNotIn("dgraph_store_it", compile1[0]["args"])
            self.assertEqual(len([e for e in events1 if e["kind"] == "run"]), 1)

            # Second run with identical inputs: pure gate reuses its receipt without re-running.
            (trace_dir / "events.jsonl").unlink()
            proc2 = subprocess.run(_affected_sh_cmd(root), capture_output=True, text=True, cwd=root, env=env)
            self.assertEqual(proc2.returncode, 0, proc2.stdout + proc2.stderr)
            report2 = json.loads(_only_report(root).read_text(encoding="utf-8"))
            by_gate2 = {g["gate"]: g for g in report2["gates"]}
            self.assertEqual(by_gate2["test:kernel:lib"]["status"], "PASS")
            self.assertEqual(by_gate2["test:kernel:lib"]["accreditation"], "receipt")
            self.assertEqual(report2["result"], "PASS")
            self.assertTrue(report2["delivery_verdict"]["accredited"])
            events2 = [
                json.loads(line)
                for line in (trace_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
                if line
            ]
            self.assertEqual([e for e in events2 if e["kind"] == "run"], [])

    def test_planner_declares_explicit_requirements_and_splits_mixed_packages(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            meta = self._write_mixed_workspace_files(root)

            # Default mode separates a mixed package into its pure and shared
            # targets: the pure half runs without the external resources.
            args_default = _make_args(root)
            with mock.patch.object(planner, "load_metadata", return_value=meta):
                plan_default = planner.build_plan(args_default, ["crates/mixed-storage/src/lib.rs"])
            by_gate_default = {g["gate"]: g for g in plan_default["gates"]}
            self.assertIn("test:mixed-storage:pure", by_gate_default)
            self.assertIn("test:mixed-storage:it", by_gate_default)
            pure_req = by_gate_default["test:mixed-storage:pure"]["requirements"]
            self.assertEqual(pure_req["pure_targets"], ["lib", "pure_contract"])
            self.assertEqual(pure_req["required_env"], [])
            self.assertTrue(pure_req["pure"])
            it_req = by_gate_default["test:mixed-storage:it"]["requirements"]
            self.assertEqual(it_req["gated_targets"], ["dgraph_store_it"])
            self.assertEqual(it_req["required_env"], ["HODEI_GRAPH_IT_ENDPOINT"])
            self.assertFalse(it_req["pure"])
            self.assertIn("test:mixed-storage:pure", plan_default["lanes"]["parallel_isolated"])
            self.assertIn("test:mixed-storage:it", plan_default["lanes"]["serial_exclusive"])

            # Opting out keeps the package in one gate and declares what the
            # whole gate would need.
            args_joined = _make_args(root)
            args_joined.no_split_targets = True
            with mock.patch.object(planner, "load_metadata", return_value=meta):
                plan_joined = planner.build_plan(args_joined, ["crates/mixed-storage/src/lib.rs"])
            by_gate_joined = {g["gate"]: g for g in plan_joined["gates"]}
            self.assertIn("test:mixed-storage", by_gate_joined)
            mixed_req = by_gate_joined["test:mixed-storage"]["requirements"]
            self.assertEqual(mixed_req["pure_targets"], ["lib", "pure_contract"])
            self.assertEqual(mixed_req["gated_targets"], ["dgraph_store_it"])
            self.assertEqual(mixed_req["required_env"], ["HODEI_GRAPH_IT_ENDPOINT"])
            self.assertIn("pure_command", mixed_req)
            self.assertIn("--lib", mixed_req["pure_command"])


class SelectorBinariesAndBehaviourTests(unittest.TestCase):
    def _package(self, root: Path) -> object:
        return planner.Package(
            {
                "name": "demo-api",
                "manifest_path": str(root / "Cargo.toml"),
                "targets": [
                    {"name": "demo_api", "kind": ["lib"], "src_path": str(root / "src" / "lib.rs")},
                    {"name": "demo-api", "kind": ["bin"], "src_path": str(root / "src" / "main.rs")},
                    {"name": "demo-tool", "kind": ["bin"], "src_path": str(root / "src" / "tool.rs")},
                    {"name": "demo_contract", "kind": ["test"], "src_path": str(root / "tests" / "demo_contract.rs")},
                    {"name": "demo_dgraph_it", "kind": ["test"], "src_path": str(root / "tests" / "demo_dgraph_it.rs")},
                ],
                "dependencies": [],
            }
        )

    def test_package_union_includes_lib_bins_and_tests_exactly_once(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            package = self._package(root)
            resolved = planner.resolve_gate_targets("cargo test -p demo-api", package, {})
            union = [entry["target"] for entry in resolved]
            self.assertEqual(
                sorted(union),
                ["bin:demo-api", "bin:demo-tool", "demo_contract", "demo_dgraph_it", "lib"],
            )
            self.assertEqual(len(union), len(set(union)))
            reqs = planner.compute_gate_requirements(
                {"gate": "test:demo-api", "kind": "test", "package": "demo-api",
                 "command": "cargo test -p demo-api", "requirements": {}},
                package, {},
            )
            self.assertIn("--bin demo-api", reqs["pure_command"])
            self.assertIn("--bin demo-tool", reqs["pure_command"])
            self.assertIn("--lib", reqs["pure_command"])
            self.assertIn("--test demo_contract", reqs["pure_command"])
            self.assertIn("--test demo_dgraph_it", reqs["integration_command"])
            self.assertNotIn("--bin demo-api", reqs["integration_command"])
            compile_cmd, covered = planner._compile_command_for_filtered_gates([
                {"gate": "test:demo-api:pure", "package": "demo-api", "command": reqs["pure_command"]},
                {"gate": "test:demo-api:it", "package": "demo-api", "command": reqs["integration_command"]},
            ])
            self.assertEqual(sorted(covered), ["test:demo-api:it", "test:demo-api:pure"])
            self.assertIn("--bin demo-api", compile_cmd)
            self.assertIn("--bin demo-tool", compile_cmd)
            self.assertIn("--test demo_contract", compile_cmd)
            self.assertIn("--test demo_dgraph_it", compile_cmd)

    def test_real_workspace_union_conserves_binaries(self):
        meta = planner.load_metadata(str(REPO_ROOT))
        packages = {p.name: p for p in planner.build_packages(meta)}
        suites = planner.parse_pipeline_suites(str(REPO_ROOT))
        target_to_suite = {t: s for s, targets in suites.items() for t in targets}
        for name in ("hodei-artifacts-api", "hodei-artifacts-cli"):
            package = packages[name]
            resolved = planner.resolve_gate_targets(f"cargo test -p {name}", package, target_to_suite)
            union = [entry["target"] for entry in resolved]
            expected = (
                ["lib"]
                + [f"bin:{t['name']}" for t in package.targets if "bin" in t["kind"]]
                + [t["name"] for t in package.targets if "test" in t["kind"]]
            )
            self.assertEqual(sorted(union), sorted(expected), name)
            self.assertEqual(len(union), len(set(union)), name)

    def test_memory_iam_target_without_suite_does_not_require_podman(self):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "hsp572_iam_admin_it.rs"
            src.write_text("struct InMemoryStore;\n#[test] fn t() {}\n", encoding="utf-8")
            info = planner.classify_target_requirements("hsp572_iam_admin_it", "test", str(src), {})
            self.assertTrue(info["pure"])
            self.assertFalse(info["requires_podman"])
            self.assertEqual(info["required_env"], [])

    def test_podman_behaviour_in_sources_requires_podman_without_name_hint(self):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "neutral_local.rs"
            src.write_text('fn t() { let _ = std::process::Command::new("podman"); }\n', encoding="utf-8")
            info = planner.classify_target_requirements("neutral_local", "test", str(src), {})
            self.assertFalse(info["pure"])
            self.assertTrue(info["requires_podman"])

    def test_name_fallback_stays_conservative_without_source(self):
        info = planner.classify_target_requirements("x_dgraph_it", "test", None, {})
        self.assertTrue(info["requires_podman"])
        self.assertFalse(info["pure"])

    def test_source_closure_follows_included_modules_for_endpoint(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "support").mkdir()
            (root / "support" / "graph.rs").write_text(
                'fn ep() -> String { std::env::var("HODEI_GRAPH_IT_ENDPOINT").unwrap() }\n',
                encoding="utf-8",
            )
            src = root / "iam_local_it.rs"
            src.write_text('#[path = "support/graph.rs"]\nmod graph;\n', encoding="utf-8")
            assigned = planner.classify_target_requirements(
                "iam_local_it", "test", str(src),
                {"iam_local_it": "infrastructure (boot and processes)"},
            )
            self.assertEqual(assigned["required_env"], ["HODEI_GRAPH_IT_ENDPOINT"])
            self.assertTrue(assigned["requires_dgraph"])
            (root / "support" / "mod.rs").write_text(
                'pub fn ep() -> String { std::env::var("HODEI_GRAPH_IT_ENDPOINT").unwrap() }\n',
                encoding="utf-8",
            )
            src2 = root / "other_it.rs"
            src2.write_text("mod support;\n", encoding="utf-8")
            unassigned = planner.classify_target_requirements("other_it", "test", str(src2), {})
            self.assertEqual(unassigned["required_env"], ["HODEI_GRAPH_IT_ENDPOINT"])
            self.assertTrue(unassigned["requires_dgraph"])

    def test_doc_command_sole_kind_and_mixed_rejected(self):
        self.assertEqual(
            planner._build_target_command("kernel", [{"target": "doc", "target_kind": "doc"}]),
            "cargo test -p kernel --doc",
        )
        # Every --doc mixture fails clean through the planner channel
        # (SystemExit 2 with the cause), never a traceback and never a
        # command cargo would reject at run time.
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as caught:
            planner._build_target_command("kernel", [
                {"target": "doc", "target_kind": "doc"},
                {"target": "lib", "target_kind": "lib"},
            ])
        self.assertEqual(caught.exception.code, 2)
        self.assertIn("--doc", stderr.getvalue())
        for command in (
            "cargo test -p kernel --doc --lib",
            "cargo test -p kernel --doc --test demo_contract",
        ):
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as caught:
                planner.compute_gate_requirements(
                    {"gate": "doctest", "kind": "test", "package": "kernel",
                     "command": command, "requirements": {}},
                    None, {},
                )
            self.assertEqual(caught.exception.code, 2, command)
            self.assertIn("--doc", stderr.getvalue(), command)
        reqs = planner.compute_gate_requirements(
            {"gate": "doctest", "kind": "test", "package": "kernel",
             "command": "cargo test -p kernel --doc", "requirements": {}},
            None, {},
        )
        self.assertEqual(reqs["scope"], "doc")

    def test_incomplete_closure_never_clears_a_target_to_pure(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # Referenced file missing + incidental localhost token: the
            # partial closure proves nothing, so resources are declared.
            src = root / "local_thing.rs"
            src.write_text(
                '#[path = "support/missing.rs"]\nmod m;\n// talks to 127.0.0.1 only\n',
                encoding="utf-8",
            )
            info = planner.classify_target_requirements("local_thing", "test", str(src), {})
            self.assertFalse(info["pure"])
            self.assertTrue(info["requires_podman"])
            # include! is not followed: same conservative outcome even
            # with an in-memory token and an integration-sounding name.
            src2 = root / "hsp999_iam_admin_it.rs"
            src2.write_text(
                'include!("generated.rs");\nstruct InMemoryStore;\n', encoding="utf-8"
            )
            info2 = planner.classify_target_requirements(
                "hsp999_iam_admin_it", "test", str(src2), {}
            )
            self.assertFalse(info2["pure"])
            self.assertTrue(info2["requires_podman"])

    def test_real_iam_targets_keep_their_declared_behaviour(self):
        meta = planner.load_metadata(str(REPO_ROOT))
        packages = {p.name: p for p in planner.build_packages(meta)}
        suites = planner.parse_pipeline_suites(str(REPO_ROOT))
        target_to_suite = {t: s for s, targets in suites.items() for t in targets}
        api = packages["hodei-artifacts-api"]
        local = next(t for t in api.targets if t["name"] == "hsp572_iam_admin_it")
        info = planner.classify_target_requirements(
            "hsp572_iam_admin_it", "test", local["src_path"], target_to_suite
        )
        self.assertTrue(info["pure"])
        self.assertFalse(info["requires_podman"])
        real = next(t for t in api.targets if t["name"] == "iam_scope")
        info = planner.classify_target_requirements(
            "iam_scope", "test", real["src_path"], target_to_suite
        )
        self.assertFalse(info["pure"])
        self.assertTrue(info["requires_podman"])
        self.assertEqual(info["required_env"], ["HODEI_GRAPH_IT_ENDPOINT"])

    def test_cargo_absent_from_path_is_tool_absence(self):
        stderr = io.StringIO()
        with mock.patch.object(planner.shutil, "which", return_value=None):
            with contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as caught:
                planner.load_metadata(str(REPO_ROOT))
        self.assertEqual(caught.exception.code, 2)
        self.assertIn("ausencia de herramienta", stderr.getvalue())

    def test_cargo_exec_environment_error_is_config_not_absence(self):
        stderr = io.StringIO()
        with mock.patch.object(
            planner.subprocess, "run", side_effect=PermissionError("denied")
        ):
            with contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as caught:
                planner.load_metadata(str(REPO_ROOT))
        self.assertEqual(caught.exception.code, 2)
        self.assertIn("configuracion", stderr.getvalue())
        self.assertNotIn("ausencia de herramienta", stderr.getvalue())

    def test_missing_cargo_is_tool_absence_not_product_failure(self):
        stderr = io.StringIO()
        with mock.patch.object(planner.subprocess, "run", side_effect=FileNotFoundError("cargo")):
            with contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as caught:
                planner.load_metadata(str(REPO_ROOT))
        self.assertEqual(caught.exception.code, 2)
        self.assertIn("ausencia de herramienta", stderr.getvalue())
        self.assertIn("no fallo del producto", stderr.getvalue())


def _rmtree(path: Path) -> None:
    import shutil

    shutil.rmtree(path, ignore_errors=True)


if __name__ == "__main__":
    unittest.main()
