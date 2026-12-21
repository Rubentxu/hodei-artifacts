#!/usr/bin/env python3
"""Fixture tests for `scripts/merge-conformance-receipts.py` (HSP-593 AC3).

The merge is the packaging-time half of the receipt rule: the report
that travels with a release may only show observations attributable
to the same artifact (release commit), the same client (a native
case's declared client and version) and the same modality (a case
some cell declares, in that cell's modality). Absence, omission or a
foreign receipt never grants verification: it is excluded, the log
says why, and a merge with nothing attributable exits 3 so the
release ships without a report instead of with somebody else's.

Run: python3 -I scripts/test_merge_conformance_receipts.py
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

MERGE = Path(__file__).resolve().parent / "merge-conformance-receipts.py"
COMMIT = "abc123commit"

# Declared cases with the shapes the matrix test renders into
# hsp142-declared-cases.json (real suite/case/client names).
DECLARED = [
    {
        "suite": "hsp111_npm_cli",
        "case": "npm_installs_through_a_group_and_again_offline_from_the_cache",
        "client": "npm",
        "modality": "group",
        "format": "npm",
        "native": True,
        "route_prefix": "/npm/",
    },
    {
        "suite": "hsp112_pypi_e2e",
        "case": "pip_downloads_a_wheel_through_the_proxy_and_its_cache_serves_when_the_upstream_dies",
        "client": "pip",
        "modality": "proxy",
        "format": "pypi",
        "native": True,
        "route_prefix": "/pypi/",
    },
    {
        "suite": "hsp110_maven_cli",
        "case": "mvn_resolves_through_a_group_and_again_offline_from_the_cache",
        "client": "mvn",
        "modality": "group",
        "format": "maven2",
        "native": True,
        "route_prefix": "/repository/",
    },
    {
        "suite": "hsp111_npm_e2e",
        "case": "proxies_and_groups_do_not_accept_publications",
        "client": "http",
        "modality": "proxy",
        "format": "npm",
        "native": False,
        "route_prefix": "/npm/",
    },
]

FAILURES = 0


def check(label, condition, detail=""):
    global FAILURES
    if condition:
        print(f"ok - {label}")
    else:
        FAILURES += 1
        print(f"FAIL: {label} {detail}", file=sys.stderr)


def receipt(path, observations, commit=COMMIT):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps({"commit": commit, "observations": observations}), encoding="utf-8"
    )


def observation(suite, case, **extra):
    base = {"suite": suite, "case": case, "outcome": "pass", "commit": COMMIT}
    base.update(extra)
    return base


SOURCE_NAMES = ("conformance.rs", "hsp142_capability_matrix.rs")
# An epoch-old mtime for the sources: the manifest written by this
# helper is newer (now) unless a case pins both timestamps.
OLD_NS = 1_000_000_000_000_000_000


def run_merge(
    work,
    receipts,
    declared=DECLARED,
    declared_name="declared.json",
    declared_ns=None,
    source_ns=OLD_NS,
    omit_source=None,
):
    declared_path = work / declared_name
    if declared is not None:
        declared_path.write_text(json.dumps(declared), encoding="utf-8")
        if declared_ns is not None:
            os.utime(declared_path, ns=(declared_ns, declared_ns))
    else:
        declared_path.unlink(missing_ok=True)
    sources = []
    for name in SOURCE_NAMES:
        source = work / name
        if name == omit_source:
            source.unlink(missing_ok=True)
        else:
            source.write_text("// fixture source\n", encoding="utf-8")
            os.utime(source, ns=(source_ns, source_ns))
        sources.append(source)
    out = work / "report.json"
    out.unlink(missing_ok=True)
    proc = subprocess.run(
        [
            sys.executable,
            "-I",
            str(MERGE),
            str(out),
            COMMIT,
            str(declared_path),
            *[str(s) for s in sources],
            "--",
            *[str(p) for p in receipts],
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    report = json.loads(out.read_text(encoding="utf-8")) if out.exists() else None
    return proc, out, report


def references(report):
    if not report:
        return []
    return [f"{o['suite']}::{o['case']}" for o in report["observations"]]


def main():
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        npm_group = observation(
            "hsp111_npm_cli",
            "npm_installs_through_a_group_and_again_offline_from_the_cache",
            client_version="npm 10.8.1",
            route="/npm/npm-all/left-pad",
        )
        pip_proxy = observation(
            "hsp112_pypi_e2e",
            "pip_downloads_a_wheel_through_the_proxy_and_its_cache_serves_when_the_upstream_dies",
            client_version="pip 24.0",
            route="/pypi/pypi-proxy/labpkg",
        )

        # Honest native receipts from two different suites' directories
        # both travel: the packager scans every *-receipts directory,
        # so a new native suite is no longer invisible at packaging.
        receipt(work / "hsp111-npm-receipts" / "npm.json", [npm_group])
        receipt(work / "hsp112-pypi-receipts" / "pip.json", [pip_proxy])
        proc, _out, report = run_merge(
            work,
            [work / "hsp111-npm-receipts/npm.json", work / "hsp112-pypi-receipts/pip.json"],
        )
        check("attributable natives merge (exit 0)", proc.returncode == 0, proc.stderr)
        check(
            "both directories' observations are shown",
            len(references(report)) == 2,
            str(report),
        )

        # A receipt of another client never shows as this case's own:
        # pnpm is not npm, however green the pass claims to be.
        foreign_client = dict(
            npm_group, client_version="pnpm 9.1.0", case=npm_group["case"]
        )
        receipt(work / "foreign-client.json", [foreign_client])
        proc, _out, report = run_merge(work, [work / "foreign-client.json"])
        check(
            "foreign client alone merges nothing (exit 3)",
            proc.returncode == 3 and report is None,
            f"rc={proc.returncode} out={report}",
        )
        check(
            "the exclusion names the declared client",
            "npm" in proc.stdout,
            proc.stdout,
        )

        # The route of another format is the receipt of another run.
        foreign_route = dict(npm_group, route="/cargo/cargo-proxy/reg")
        receipt(work / "foreign-route.json", [foreign_route])
        proc, _out, report = run_merge(work, [work / "foreign-route.json"])
        check(
            "foreign route alone merges nothing (exit 3)",
            proc.returncode == 3 and report is None,
            f"rc={proc.returncode} out={report}",
        )

        # A version that names the client but no version of it is the
        # receipt of no run one can vouch for.
        no_version = dict(npm_group, client_version="npm unknown")
        receipt(work / "no-version.json", [no_version])
        proc, _out, report = run_merge(work, [work / "no-version.json"])
        check(
            "client without a readable version merges nothing",
            proc.returncode == 3 and report is None,
            f"rc={proc.returncode} out={report}",
        )

        # Maven answers to its long name, as the Rust predicate allows.
        maven_group = observation(
            "hsp110_maven_cli",
            "mvn_resolves_through_a_group_and_again_offline_from_the_cache",
            client_version="Apache Maven 3.9.9",
            route="/repository/mvn-group/com/hodei/uat/lib",
        )
        receipt(work / "maven.json", [maven_group])
        proc, _out, report = run_merge(work, [work / "maven.json"])
        check(
            "the mvn long name attributes (exit 0)",
            proc.returncode == 0 and len(references(report)) == 1,
            f"rc={proc.returncode} err={proc.stderr}",
        )

        # A case nobody declares is not shown, however it is stamped.
        invented = observation(
            "_suite_falsa", "caso_inventado", client_version="npm 10.8.1", route="/npm/x"
        )
        receipt(work / "invented.json", [invented])
        proc, _out, report = run_merge(work, [work / "invented.json"])
        check(
            "undeclared case alone merges nothing (exit 3)",
            proc.returncode == 3 and report is None,
            f"rc={proc.returncode} out={report}",
        )

        # Another build's receipt, and an observation of another build
        # inside this build's envelope, both stay out.
        receipt(work / "other-build.json", [pip_proxy], commit="another-build-aaaa")
        poisoned = dict(pip_proxy, commit="another-build-aaaa")
        receipt(work / "poisoned.json", [poisoned])
        for name in ("other-build.json", "poisoned.json"):
            proc, _out, report = run_merge(work, [work / name])
            check(
                f"{name} merges nothing (exit 3)",
                proc.returncode == 3 and report is None,
                f"rc={proc.returncode} out={report}",
            )

        # Two receipts observing the same declared case contradict
        # each other: the merge refuses and packages nothing.
        receipt(work / "dup-a.json", [npm_group])
        receipt(work / "dup-b.json", [npm_group])
        proc, out, _report = run_merge(work, [work / "dup-a.json", work / "dup-b.json"])
        check(
            "duplicate declared case refuses (exit 1, no report)",
            proc.returncode == 1 and not out.exists(),
            f"rc={proc.returncode}",
        )

        # Without the declared-cases manifest nothing is attributable:
        # absence is not verification at packaging time either.
        proc, out, report = run_merge(work, [work / "dup-a.json"], declared=None)
        check(
            "missing declared manifest merges nothing (exit 3)",
            proc.returncode == 3 and not out.exists(),
            f"rc={proc.returncode} out={report}",
        )

        # A stale manifest — rendered by an earlier selection and left
        # on disk while a generating source moved — attributes
        # nothing (HSP-593 amendment): the merge fails closed with
        # exit 3 and no report, and the log names the newer source.
        # The packager does not re-render; freshness is the gate's
        # proof, checked here against mtimes.
        pinned = 2_000_000_000_000_000_000
        proc, out, report = run_merge(
            work,
            [work / "dup-a.json"],
            declared_ns=pinned,
            source_ns=pinned + 1,
        )
        check(
            "stale manifest merges nothing (exit 3, no report)",
            proc.returncode == 3 and not out.exists() and report is None,
            f"rc={proc.returncode} err={proc.stderr}",
        )
        check(
            "the stale log names the newer source",
            "stale" in proc.stderr and "conformance.rs" in proc.stderr,
            proc.stderr,
        )
        # Equal timestamps prove no order: also stale.
        proc, out, report = run_merge(
            work,
            [work / "dup-a.json"],
            declared_ns=pinned,
            source_ns=pinned,
        )
        check(
            "manifest as new as its source is stale too (exit 3)",
            proc.returncode == 3 and not out.exists(),
            f"rc={proc.returncode} err={proc.stderr}",
        )
        # A missing source cannot prove freshness either.
        proc, out, report = run_merge(
            work, [work / "dup-a.json"], omit_source="hsp142_capability_matrix.rs"
        )
        check(
            "missing manifest source merges nothing (exit 3)",
            proc.returncode == 3 and not out.exists(),
            f"rc={proc.returncode} err={proc.stderr}",
        )
        # And a fresh manifest (strictly newer than both sources)
        # follows the ordinary path to a report.
        proc, _out, report = run_merge(
            work,
            [work / "dup-a.json"],
            declared_ns=pinned + 10,
            source_ns=pinned,
        )
        check(
            "fresh manifest merges normally (exit 0)",
            proc.returncode == 0 and len(references(report)) == 1,
            f"rc={proc.returncode} err={proc.stderr}",
        )

        # A protocol case binds no client identity: its pass is shown
        # without a client version or route, as the Rust verifier
        # accepts it.
        protocol = observation(
            "hsp111_npm_e2e", "proxies_and_groups_do_not_accept_publications"
        )
        receipt(work / "protocol.json", [protocol])
        proc, _out, report = run_merge(work, [work / "protocol.json"])
        check(
            "protocol pass without identity is shown (exit 0)",
            proc.returncode == 0 and len(references(report)) == 1,
            f"rc={proc.returncode} err={proc.stderr}",
        )

        # An attributable failure is shown as a failure: the report is
        # honest about runs that did not hold, never green by omission.
        failed = dict(npm_group, outcome="fail")
        receipt(work / "failed.json", [failed])
        proc, _out, report = run_merge(work, [work / "failed.json"])
        check(
            "attributable failure travels as failure",
            proc.returncode == 0
            and report is not None
            and report["observations"][0]["outcome"] == "fail",
            f"rc={proc.returncode} out={report}",
        )

    if FAILURES:
        print(f"suite RED: {FAILURES} check(s) failed", file=sys.stderr)
        return 1
    print("suite ok: merge-conformance-receipts attribution holds")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
