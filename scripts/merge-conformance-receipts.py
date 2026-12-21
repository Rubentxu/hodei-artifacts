#!/usr/bin/env python3
"""Merge the conformance receipts of one build into its release report.

Usage:
    merge-conformance-receipts.py <out> <release-commit> <declared.json>
        <source-of-declared>... -- <receipt>...

The sources are the files that generate the manifest:
`crates/hodei-catalog/src/conformance.rs` and the matrix test that
renders it (`tests/hsp142_capability_matrix.rs`).

Every receipt is an ObservationReport: an envelope naming the build
whose run produced the observations it carries. Only observations
attributable to THIS release travel into the report (HSP-593 AC3):

- same artifact: the envelope and every observation name the release
  commit (the per-observation rule of HSP-396 P2 — an envelope of this
  build carrying an observation of another build is excluded
  observation by observation, never by envelope alone);
- declared case: the suite/case pair is a concrete case the registry
  declares, in the modality that case declares. The declaration is
  rendered by the matrix test into ``hsp142-declared-cases.json`` from
  the same Rust registry the verifier reads, so this script carries no
  second copy of the matrix. An observation of a case nobody declares
  is excluded and the log says so;
- fresh manifest (HSP-593 amendment): the manifest must be strictly
  newer than every source that generates it. A manifest rendered by
  an earlier selection, left on disk while the registry moved, is
  stale: nothing is attributable against it (exit 3, the log names
  the newer source). The packager does not re-render it — rendering
  is the selection test's job, run before packaging as the release
  gate does — so a stale or missing source fails closed here instead
  of silently attributing against yesterday's declaration;
- same client (native cases only): the recorded `client_version`
  names the declared client and a version of it — the mirror of
  `client_version_is_compatible` in `crates/hodei-catalog` — and the
  recorded `route` lives under the format's mount prefix. A receipt
  of another client, or of a run that went somewhere else, is
  excluded and the log says so. Protocol cases examine the wire, not
  a client binary, and bind no identity, exactly as the Rust
  verifier (`verify_observation`) treats them.

Two receipts observing the same declared case contradict each other:
the merge refuses and packages nothing. Absence is never turned into
verification: no attributable observations — wrong build, undeclared
cases, foreign clients, a missing/unreadable declared-cases
manifest, or a stale one — exits 3, and the caller ships the release
without a report and says so. Receipts the grammar cannot read
exit 1.

Exit codes: 0 report written, 1 unreadable/contradictory receipts,
3 nothing attributable to this build.
"""

import json
import os
import re
import sys

SPELLINGS = {
    "mvn": ("mvn", "maven"),
    "hf": ("hf", "huggingface"),
    "dnf": ("dnf", "yum"),
}


def words_of(text):
    return [word for word in re.split(r"[^0-9a-z]+", text.lower()) if word]


def client_version_is_compatible(client, client_version):
    """Mirror of the Rust predicate: names the client, with a version."""
    words = words_of(client_version)
    spellings = SPELLINGS.get(client, (client,))
    return any(
        spelling in words
        and any(
            any(character.isdigit() for character in word) and word not in spellings
            for word in words
        )
        for spelling in spellings
    )


def load_declared(path):
    """The declared cases by reference, or None when unattributable.

    A manifest that is absent, unreadable, not a list, or that
    declares one case twice cannot attribute any observation: the
    merge then shows nothing (exit 3), never everything.
    """
    try:
        with open(path, encoding="utf-8") as handle:
            entries = json.load(handle)
    except (OSError, json.JSONDecodeError) as error:
        print(
            f"declared-cases manifest {path} cannot be read ({error}): "
            "no observation can be attributed to a declared case",
            file=sys.stderr,
        )
        return None
    if not isinstance(entries, list):
        print(
            f"declared-cases manifest {path} is not a list of cases: "
            "no observation can be attributed",
            file=sys.stderr,
        )
        return None
    declared = {}
    for entry in entries:
        if not isinstance(entry, dict):
            continue
        reference = f"{entry.get('suite')}::{entry.get('case')}"
        if reference in declared:
            print(
                f"declared-cases manifest {path} declares `{reference}` twice: "
                "no observation can be attributed",
                file=sys.stderr,
            )
            return None
        declared[reference] = entry
    return declared


def is_attributable(observation, declared_case):
    """Whether a native observation names its declared client and route.

    Returns (True, "") when the identity lines up, or (False, reason)
    naming what does not: the report excludes the observation and the
    log says why, so an excluded receipt never masquerades as a run
    that verified nothing silently.
    """
    client = declared_case.get("client", "")
    version = observation.get("client_version")
    if not isinstance(version, str) or not client_version_is_compatible(client, version.strip()):
        return False, (
            f"recorded client version {version!r} does not name the declared "
            f"client `{client}` with a version"
        )
    route = observation.get("route")
    prefix = declared_case.get("route_prefix", "")
    if not isinstance(route, str) or not route.strip().startswith(prefix):
        return False, (
            f"recorded route {route!r} is not a route of "
            f"`{declared_case.get('format')}` (mount `{prefix}`...)"
        )
    return True, ""


def stale_reason(declared_path, source_paths):
    """Why the manifest cannot be trusted as fresh, or None when it can.

    Fresh means strictly newer than every source that generates it:
    an equal timestamp proves nothing about the order the render and
    the edit happened in, so equal is stale too. A missing source
    cannot prove freshness either. A missing manifest answers None
    here — `load_declared` already refuses it with its own log.
    """
    try:
        declared_mtime = os.stat(declared_path).st_mtime_ns
    except OSError:
        return None
    for source in source_paths:
        try:
            source_mtime = os.stat(source).st_mtime_ns
        except OSError as error:
            return f"the manifest source {source} cannot be read ({error})"
        if declared_mtime <= source_mtime:
            return (
                f"the declared-cases manifest {declared_path} is not newer "
                f"than its source {source}: it may predate the current "
                "registry declaration"
            )
    return None


def main(argv):
    if "--" not in argv:
        print(
            "usage: merge-conformance-receipts.py <out> <commit> <declared.json> "
            "<source>... -- <receipt>...",
            file=sys.stderr,
        )
        return 1
    separator = argv.index("--")
    fixed, receipt_paths = argv[1:separator], argv[separator + 1 :]
    if len(fixed) < 4:
        print(
            "usage: merge-conformance-receipts.py <out> <commit> <declared.json> "
            "<source>... -- <receipt>...",
            file=sys.stderr,
        )
        return 1
    out_path, release_commit, declared_path, *source_paths = fixed
    stale = stale_reason(declared_path, source_paths)
    if stale is not None:
        print(f"declared-cases manifest stale: {stale}: nothing is attributable", file=sys.stderr)
        return 3
    declared = load_declared(declared_path)
    if declared is None:
        return 3
    observations = []
    seen = set()
    for path in sorted(receipt_paths):
        with open(path, encoding="utf-8") as handle:
            try:
                report = json.load(handle)
            except json.JSONDecodeError as error:
                print(f"error: receipt {path} does not parse: {error}", file=sys.stderr)
                return 1
        commit = report.get("commit")
        if not isinstance(commit, str) or not commit.strip():
            print(
                f"error: receipt {path} carries no build commit: it says nothing "
                "about whose run it is",
                file=sys.stderr,
            )
            return 1
        if commit != release_commit:
            print(f"receipt excluded (other build): {path} claims build {commit}")
            continue
        for observation in report.get("observations", []):
            suite = observation.get("suite")
            case = observation.get("case")
            outcome = observation.get("outcome")
            if not suite or not case or outcome not in ("pass", "fail", "not_run"):
                print(
                    f"error: receipt {path} carries an observation the grammar "
                    f"cannot read: {observation}",
                    file=sys.stderr,
                )
                return 1
            reference = f"{suite}::{case}"
            # Per observation, not per envelope (HSP-396 P2): a receipt
            # whose envelope names this build can still carry an
            # observation of another build, and the verifier refuses
            # any observation whose commit is not the release commit.
            observation_commit = observation.get("commit")
            if observation_commit != release_commit:
                print(
                    f"observation excluded (other build): `{reference}` of "
                    f"{path} claims build {observation_commit}"
                )
                continue
            declared_case = declared.get(reference)
            if declared_case is None:
                print(
                    f"observation excluded (not a declared case): `{reference}` "
                    f"of {path} is declared by no cell of this registry"
                )
                continue
            if reference in seen:
                print(
                    f"error: two receipts observe `{reference}`: one case, one "
                    "run; a contradictory report packages nothing",
                    file=sys.stderr,
                )
                return 1
            seen.add(reference)
            if declared_case.get("native"):
                attributable, reason = is_attributable(observation, declared_case)
                if not attributable:
                    print(
                        f"observation excluded (foreign receipt): `{reference}` "
                        f"({declared_case.get('format')}/{declared_case.get('modality')}) "
                        f"of {path}: {reason}"
                    )
                    continue
            observations.append(observation)

    if not observations:
        return 3

    with open(out_path, "w", encoding="utf-8") as handle:
        json.dump(
            {"commit": release_commit, "observations": observations},
            handle,
            indent=2,
            sort_keys=True,
        )
        handle.write("\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
