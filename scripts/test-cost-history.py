#!/usr/bin/env python3
"""Lightweight local test-cost history collector and offline HTML trend renderer.

Reuses existing reports from `scripts/test-affected.sh`, `pipeline.kts`, and
`target/uat/perf-lab-*.json` to produce per-run JSON files under
`target/reports/runs/` and a 100% offline static HTML trend report at
`target/reports/index.html`.

HSP-591 duration contract (additive, backward compatible): new records
carry `wall_duration_ms` (clock time), `accumulated_work_ms` (sum of
counted phases, the same value as the retained `total_duration_ms`
alias), `overlap_ms`, and a `comparability_key` (selection, effective
resources including `cpu_governor` and `effective_jobs`,
`configuration`, and `cache_temperature`). Legacy records without the
key stay comparable with each other; a declared UNKNOWN factor never
compares equal, and concurrent trials / UNKNOWN limits are excluded
from -- never mixed into -- the p50/p95 summaries. Below
`MIN_INTERPRETABLE_SAMPLES` (3) included samples, percentiles are
reported next to their count but flagged `TOO_FEW_SAMPLES`. Summaries
are read-only and run files are published atomically.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import html
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time
from typing import Any

try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX fallback
    fcntl = None  # type: ignore[assignment]


def _load_shared_verdict_helper():
    """Load the unified delivery verdict helper from the sibling planner module."""
    here = Path(__file__).resolve().parent
    for name in ("real-planner.py", "test-affected.py"):
        candidate = here / name
        if not candidate.is_file():
            continue
        try:
            source = candidate.read_text(encoding="utf-8", errors="ignore")
        except OSError:
            continue
        if "def evaluate_delivery_verdict" not in source:
            continue
        spec = importlib.util.spec_from_file_location("_hodei_shared_verdict", candidate)
        if spec is None or spec.loader is None:
            continue
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        helper = getattr(module, "evaluate_delivery_verdict", None)
        if callable(helper):
            return helper
    raise RuntimeError(
        "unable to load shared evaluate_delivery_verdict helper from sibling test-affected.py"
    )


evaluate_delivery_verdict = _load_shared_verdict_helper()

SCHEMA = "hodei.test-cost-history/v1"
UNKNOWN = "UNKNOWN"
VALID_PHASES = ("setup", "compile", "link", "execution")
# Below this many included samples p50/p95 are reported next to their
# count but flagged TOO_FEW_SAMPLES: with 1-2 values a p95 degenerates
# to the max and neither percentile supports a comparison (HSP-591).
MIN_INTERPRETABLE_SAMPLES = 3
PHASE_ALIASES = {
    "setup": "setup",
    "compile": "compile",
    "build": "compile",
    "link": "link",
    "execution": "execution",
    "exec": "execution",
    "test": "execution",
}
VALID_STATUSES = ("PASSED", "FAILED", "NOT_RUN", "BLOCKED")
# Test-count buckets keep their original triple: BLOCKED is a phase/guarantee
# status (attempted, environment prevented execution), not a test outcome.
COUNT_STATUSES = ("PASSED", "FAILED", "NOT_RUN")
# The unit `test_counts` is expressed in. Mixing units in one run made the
# counters meaningless, so each source states its own and never mixes them.
VALID_COUNT_UNITS = ("tests", "stages", "replicas")
# Every input and output of the recorder lives under `<repo>/target/reports`.
REPORTS_ROOT_PARTS = ("target", "reports")
PHASES_LOG_NAME = ".pipeline-phases.jsonl"

FORBIDDEN_KEYS = frozenset({
    "root",
    "user",
    "username",
    "author",
    "email",
    "hostname",
    "host_name",
    "env",
    "environment",
    "credentials",
    "token",
    "secret",
    "password",
    "passwd",
    "api_key",
    "apikey",
    "access_key",
    "secret_key",
    "private_key",
    "authorization",
})

REDACTION_PATTERNS: tuple[tuple[re.Pattern[str], str], ...] = (
    (re.compile(r"/home/[^\s/\"']+"), "/home/<REDACTED>"),
    (re.compile(r"/Users/[^\s/\"']+"), "/Users/<REDACTED>"),
    (re.compile(r"C:\\Users\\[^\s\\\"']+"), r"C:\\Users\\<REDACTED>"),
    (re.compile(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}"), "<REDACTED_EMAIL>"),
    (re.compile(r"(Bearer\s+)[A-Za-z0-9._\-~+/]+=*", re.IGNORECASE), r"\1<REDACTED>"),
    (re.compile(r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b"), "<REDACTED_TOKEN>"),
    (re.compile(r"\bgithub_pat_[A-Za-z0-9_]{20,}\b"), "<REDACTED_TOKEN>"),
    (re.compile(r"\bsk-[A-Za-z0-9]{20,}\b"), "<REDACTED_TOKEN>"),
    (re.compile(r"\bAKIA[0-9A-Z]{16}\b"), "<REDACTED_TOKEN>"),
    (re.compile(r"\bxox[baprs]-[A-Za-z0-9-]+\b"), "<REDACTED_TOKEN>"),
    (re.compile(r"(https?://)[^:\s/@]+:[^@\s/@]+@"), r"\1<REDACTED>@"),
    (
        re.compile(
            r"(\b[A-Za-z0-9_]*(?:password|passwd|secret|token|api_key|apikey|access_key|secret_key|private_key|authorization)"
            r"\s*[:=]\s*['\"]?)([^\s'\",;]+)(['\"]?)",
            re.IGNORECASE,
        ),
        r"\1<REDACTED>\3",
    ),
)

CARGO_TEST_SUMMARY_RE = re.compile(
    r"test result:\s+(?:ok|FAILED)\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored;"
)
EXPLICIT_SKIP_LINE_RE = re.compile(
    r"^\s*(?:NOT_RUN:|SKIPPED(?::|\s|$)|SKIP:)",
    re.IGNORECASE,
)


def redact_text(value: str) -> str:
    """Redact personal paths, emails, credentials, and tokens from a string."""
    result = value
    for pattern, replacement in REDACTION_PATTERNS:
        result = pattern.sub(replacement, result)
    return result


def sanitize_value(value: Any) -> Any:
    """Recursively strip forbidden PII/secret keys and redact strings."""
    if isinstance(value, dict):
        cleaned: dict[str, Any] = {}
        for key, item in value.items():
            if str(key).lower() in FORBIDDEN_KEYS:
                continue
            cleaned[key] = sanitize_value(item)
        return cleaned
    if isinstance(value, list):
        return [sanitize_value(item) for item in value]
    if isinstance(value, str):
        return redact_text(value)
    return value


def _read_text_optional(path: Path) -> str | None:
    try:
        return path.read_text(encoding="utf-8").strip()
    except OSError:
        return None


def collect_initial_resources(
    limits: str = UNKNOWN,
    host_override: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Collect non-identifying initial host resources; use UNKNOWN when unavailable."""
    if host_override is not None:
        return {
            "cpu_cores": host_override.get("cpu_cores", host_override.get("nproc", UNKNOWN)) or UNKNOWN,
            "mem_total_kib": host_override.get("mem_total_kib", host_override.get("mem_total", UNKNOWN)) or UNKNOWN,
            "mem_available_kib": host_override.get("mem_available_kib", UNKNOWN) or UNKNOWN,
            "cpu_governor": host_override.get("cpu_governor", UNKNOWN) or UNKNOWN,
            "load_avg_1m": host_override.get("load_avg_1m", UNKNOWN) or UNKNOWN,
            "limits": redact_text(str(limits or UNKNOWN)),
        }

    cpu_cores: int | str = os.cpu_count() or UNKNOWN

    mem_total_kib: int | str = UNKNOWN
    mem_available_kib: int | str = UNKNOWN
    meminfo = _read_text_optional(Path("/proc/meminfo"))
    if meminfo:
        for line in meminfo.splitlines():
            if line.startswith("MemTotal:"):
                parts = line.split()
                if len(parts) >= 2 and parts[1].isdigit():
                    mem_total_kib = int(parts[1])
            elif line.startswith("MemAvailable:"):
                parts = line.split()
                if len(parts) >= 2 and parts[1].isdigit():
                    mem_available_kib = int(parts[1])

    governor_raw = _read_text_optional(
        Path("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
    )
    cpu_governor: str = governor_raw if governor_raw else UNKNOWN

    load_avg_1m: float | str = UNKNOWN
    loadavg_raw = _read_text_optional(Path("/proc/loadavg"))
    if loadavg_raw:
        first = loadavg_raw.split()[0]
        try:
            load_avg_1m = float(first)
        except ValueError:
            load_avg_1m = UNKNOWN

    return {
        "cpu_cores": cpu_cores,
        "mem_total_kib": mem_total_kib,
        "mem_available_kib": mem_available_kib,
        "cpu_governor": cpu_governor,
        "load_avg_1m": load_avg_1m,
        "limits": redact_text(str(limits or UNKNOWN)),
    }


def _normalize_phase(raw_phase: str) -> str:
    return PHASE_ALIASES.get(str(raw_phase or "").strip().lower(), "execution")


def _normalize_status(raw_status: str) -> str:
    upper = raw_status.strip().upper()
    if upper in ("PASS", "PASSED", "OK", "SUCCESS"):
        return "PASSED"
    if upper in ("FAIL", "FAILED", "ERROR"):
        return "FAILED"
    if upper == "BLOCKED":
        return "BLOCKED"
    if upper in ("NOT_RUN", "SKIP", "SKIPPED", "IGNORED"):
        return "NOT_RUN"
    return "NOT_RUN"


def _classify_gate_phase(gate_name: str, kind: str) -> str:
    lower_gate = gate_name.lower()
    lower_kind = kind.lower()
    if lower_kind in ("fmt", "openapi", "setup") or lower_gate.startswith("fmt"):
        return "setup"
    if lower_kind in ("clippy", "build", "compile") or lower_gate.startswith("clippy"):
        return "compile"
    if lower_kind == "link":
        return "link"
    return "execution"


def _resource_or_unknown(value: Any, cast_type: type = int) -> Any:
    if value is None or value == "" or value == UNKNOWN:
        return UNKNOWN
    try:
        return cast_type(value)
    except (TypeError, ValueError):
        return UNKNOWN


def _make_phase(
    name: str,
    stage: str,
    duration_ms: int,
    status: str,
    cpu_user_ms: Any = UNKNOWN,
    cpu_sys_ms: Any = UNKNOWN,
    cpu_pct: Any = UNKNOWN,
    max_rss_kib: Any = UNKNOWN,
    counted_in_total: bool = True,
    duration_measured: bool = True,
    mandatory: bool = True,
    skip_legitimate: bool = False,
    started_at_ms: Any = None,
    ended_at_ms: Any = None,
) -> dict[str, Any]:
    duration = max(0, int(duration_ms))
    cpu_user = _resource_or_unknown(cpu_user_ms, int)
    cpu_sys = _resource_or_unknown(cpu_sys_ms, int)
    cpu_pct_value = _resource_or_unknown(cpu_pct, float)
    if cpu_pct_value == UNKNOWN and UNKNOWN not in (cpu_user, cpu_sys) and duration > 0:
        # CPU time over wall time of the same step: above 100 means parallel cores.
        cpu_pct_value = round((cpu_user + cpu_sys) * 100.0 / duration, 1)
    phase_dict: dict[str, Any] = {
        "name": _normalize_phase(name),
        "stage": redact_text(stage),
        "duration_ms": duration,
        "duration_measured": bool(duration_measured),
        "counted_in_total": bool(counted_in_total),
        "mandatory": bool(mandatory),
        "status": _normalize_status(status),
        "cpu_user_ms": cpu_user,
        "cpu_sys_ms": cpu_sys,
        "cpu_pct": cpu_pct_value,
        "max_rss_kib": _resource_or_unknown(max_rss_kib, int),
    }
    if skip_legitimate:
        phase_dict["skip_legitimate"] = True
    # Optional epoch bounds let a reader derive the run wall span and the
    # overlap between parallel branches; absent on legacy phases.
    if isinstance(started_at_ms, int) and isinstance(ended_at_ms, int) and ended_at_ms >= started_at_ms:
        phase_dict["started_at_ms"] = started_at_ms
        phase_dict["ended_at_ms"] = ended_at_ms
    return phase_dict


def compute_percentile(values: list[int | float], percentile: float) -> float | None:
    """Compute a deterministic linear-interpolated percentile (e.g. p50, p95)."""
    if not values:
        return None
    ordered = sorted(float(v) for v in values)
    if len(ordered) == 1:
        return round(ordered[0], 1)
    rank = (len(ordered) - 1) * (percentile / 100.0)
    low = int(rank)
    high = min(low + 1, len(ordered) - 1)
    frac = rank - low
    interpolated = ordered[low] + (ordered[high] - ordered[low]) * frac
    return round(interpolated, 1)


def summarize_run_phases(phases: list[dict[str, Any]]) -> dict[str, Any]:
    """Summarize compile vs execution durations, CPU/RSS, and NOT_RUN phase count for one run."""
    by_phase: dict[str, int] = {name: 0 for name in VALID_PHASES}
    not_run_phases = 0
    cpu_user_vals: list[int] = []
    cpu_sys_vals: list[int] = []
    rss_vals: list[int] = []

    for phase in phases:
        name = _normalize_phase(str(phase.get("name", "execution")))
        status = _normalize_status(str(phase.get("status", "NOT_RUN")))
        if status == "NOT_RUN":
            not_run_phases += 1
        if phase.get("counted_in_total", True):
            by_phase[name] += max(0, int(phase.get("duration_ms") or 0))
        if status != "NOT_RUN":
            if isinstance(phase.get("cpu_user_ms"), (int, float)):
                cpu_user_vals.append(int(phase["cpu_user_ms"]))
            if isinstance(phase.get("cpu_sys_ms"), (int, float)):
                cpu_sys_vals.append(int(phase["cpu_sys_ms"]))
            if isinstance(phase.get("max_rss_kib"), (int, float)):
                rss_vals.append(int(phase["max_rss_kib"]))

    accumulated = sum(by_phase.values())
    span_wall = _phase_span_wall_ms(phases)
    return {
        "setup_ms": by_phase["setup"],
        "compile_ms": by_phase["compile"],
        "link_ms": by_phase["link"],
        "compile_and_link_ms": by_phase["compile"] + by_phase["link"],
        "execution_ms": by_phase["execution"],
        # Accumulated phase work and wall span are different quantities:
        # parallel branches inflate the sum without inflating the wait.
        "accumulated_work_ms": accumulated,
        "wall_duration_ms": span_wall if span_wall is not None else UNKNOWN,
        "overlap_ms": (accumulated - span_wall) if span_wall is not None else UNKNOWN,
        "not_run_phases": not_run_phases,
        "cpu_user_ms": sum(cpu_user_vals) if cpu_user_vals else UNKNOWN,
        "cpu_sys_ms": sum(cpu_sys_vals) if cpu_sys_vals else UNKNOWN,
        "max_rss_kib": max(rss_vals) if rss_vals else UNKNOWN,
    }


def summarize_phases(runs: list[dict[str, Any]]) -> dict[str, dict[str, Any]]:
    """Aggregate per-phase p50/p95 across runs, separating NOT_RUN.

    Read-only: `runs` is never mutated. A concurrent trial (timing
    contaminated by another concurrent run) and a run with UNKNOWN
    limits never feed the percentiles; they are counted as exclusions
    next to the figures instead of being silently mixed into them.
    Percentiles are interpretable only over the included samples.
    """
    buckets: dict[str, dict[str, Any]] = {
        name: {
            "durations": [],
            "cpu_user": [],
            "cpu_sys": [],
            "max_rss": [],
            "not_run": 0,
            "excluded_concurrent": 0,
            "excluded_unknown_limits": 0,
        }
        for name in VALID_PHASES
    }

    for run in runs:
        concurrent = _is_concurrent_trial(run)
        unknown_limits = _limits_class(run) == UNKNOWN
        for phase in run.get("phases", []):
            name = _normalize_phase(str(phase.get("name", "execution")))
            bucket = buckets[name]
            status = _normalize_status(str(phase.get("status", "NOT_RUN")))
            if status == "NOT_RUN":
                bucket["not_run"] += 1
                continue
            if not phase.get("duration_measured", True):
                continue
            if not phase.get("counted_in_total", True):
                continue
            if concurrent:
                bucket["excluded_concurrent"] += 1
                continue
            if unknown_limits:
                bucket["excluded_unknown_limits"] += 1
                continue
            bucket["durations"].append(max(0, int(phase.get("duration_ms") or 0)))
            if isinstance(phase.get("cpu_user_ms"), (int, float)):
                bucket["cpu_user"].append(int(phase["cpu_user_ms"]))
            if isinstance(phase.get("cpu_sys_ms"), (int, float)):
                bucket["cpu_sys"].append(int(phase["cpu_sys_ms"]))
            if isinstance(phase.get("max_rss_kib"), (int, float)):
                bucket["max_rss"].append(int(phase["max_rss_kib"]))

    summary: dict[str, dict[str, Any]] = {}
    for name in VALID_PHASES:
        bucket = buckets[name]
        durations = bucket["durations"]
        cpu_user = bucket["cpu_user"]
        cpu_sys = bucket["cpu_sys"]
        max_rss = bucket["max_rss"]
        # Fewer than MIN_INTERPRETABLE_SAMPLES values cannot support a
        # p95 (with 1-2 samples it degenerates to the max / near-max) nor
        # a meaningful p50: the figures are still reported next to their
        # sample count, but flagged not interpretable instead of being
        # presented as comparable statistics.
        interpretable = len(durations) >= MIN_INTERPRETABLE_SAMPLES
        has_samples = len(durations) >= 1
        reasons: list[str] = []
        if bucket["excluded_concurrent"]:
            reasons.append("CONCURRENT_TRIAL_EXCLUDED")
        if bucket["excluded_unknown_limits"]:
            reasons.append("UNKNOWN_LIMITS_EXCLUDED")
        if not has_samples:
            reasons.append("NO_INTERPRETABLE_SAMPLES")
        elif not interpretable:
            reasons.append("TOO_FEW_SAMPLES")
        summary[name] = {
            "samples": len(durations),
            "not_run": bucket["not_run"],
            "excluded_concurrent": bucket["excluded_concurrent"],
            "excluded_unknown_limits": bucket["excluded_unknown_limits"],
            "interpretable": interpretable,
            "reasons": reasons,
            "total_ms": sum(durations),
            "p50_ms": compute_percentile(durations, 50.0) if has_samples else None,
            "p95_ms": compute_percentile(durations, 95.0) if has_samples else None,
            "cpu_user_p50_ms": compute_percentile(cpu_user, 50.0) if cpu_user else UNKNOWN,
            "cpu_user_p95_ms": compute_percentile(cpu_user, 95.0) if cpu_user else UNKNOWN,
            "cpu_sys_p50_ms": compute_percentile(cpu_sys, 50.0) if cpu_sys else UNKNOWN,
            "cpu_sys_p95_ms": compute_percentile(cpu_sys, 95.0) if cpu_sys else UNKNOWN,
            "max_rss_p50_kib": compute_percentile(max_rss, 50.0) if max_rss else UNKNOWN,
            "max_rss_p95_kib": compute_percentile(max_rss, 95.0) if max_rss else UNKNOWN,
            "max_rss_max_kib": max(max_rss) if max_rss else UNKNOWN,
        }
    return summary


def comparable_total_ms(phases: list[dict[str, Any]]) -> int:
    """Sum of the phases that belong to the comparable total (seeding is excluded).

    This is accumulated phase work, not wall time: overlapping parallel
    branches are summed, so it can exceed `wall_duration_ms`. New records
    expose it as `accumulated_work_ms` and keep `total_duration_ms` as
    the compatible alias.
    """
    return sum(int(p["duration_ms"]) for p in phases if p.get("counted_in_total", True))


def _phase_span_wall_ms(phases: list[dict[str, Any]]) -> int | None:
    """Wall span from phase epoch bounds, or None unless every phase has both."""
    if not phases:
        return None
    starts: list[int] = []
    ends: list[int] = []
    for phase in phases:
        start, end = phase.get("started_at_ms"), phase.get("ended_at_ms")
        if not isinstance(start, int) or not isinstance(end, int) or end < start:
            return None
        starts.append(start)
        ends.append(end)
    return max(0, max(ends) - min(starts))


def _normalize_cache_temperature(value: Any) -> str:
    text = str(value or "").strip().lower()
    return text if text in ("cold", "warm") else "unknown"


def _normalize_effective_jobs(value: Any) -> Any:
    """Effective parallelism (jobs/branches), or UNKNOWN when not declared."""
    if isinstance(value, bool) or value is None or value == "" or value == UNKNOWN:
        return UNKNOWN
    try:
        jobs = int(value)  # type: ignore[arg-type]
    except (TypeError, ValueError):
        return UNKNOWN
    return jobs if jobs > 0 else UNKNOWN


def _normalize_configuration(value: Any) -> str:
    text = redact_text(str(value or "")).strip()
    # Canonicalize every spelling of "unknown" (any case) to UNKNOWN so
    # it can never compare equal to another unknown configuration.
    if not text or text.lower() == "unknown":
        return UNKNOWN
    return text


def comparability_key_for(
    *,
    selected_suite: str,
    mode: str,
    counts_unit: str,
    resources: dict[str, Any] | None,
    effective_jobs: Any = UNKNOWN,
    cache_temperature: Any = "unknown",
    configuration: Any = UNKNOWN,
) -> dict[str, Any]:
    """The factors that must match before two durations may be compared.

    Selection, effective resources (including parallelism), configuration,
    and cache temperature. An undeclared factor stays UNKNOWN and, like an
    UNKNOWN limit, is never equal to anything.
    """
    res = resources or {}
    raw_limits = str(res.get("limits") or UNKNOWN).strip()
    return {
        "selected_suite": str(selected_suite or UNKNOWN),
        "mode": str(mode or UNKNOWN),
        "counts_unit": str(counts_unit or UNKNOWN),
        "limits_class": raw_limits.split()[0] if raw_limits else UNKNOWN,
        "cpu_cores": res.get("cpu_cores", UNKNOWN),
        "mem_total_kib": res.get("mem_total_kib", UNKNOWN),
        "cpu_governor": res.get("cpu_governor", UNKNOWN) or UNKNOWN,
        "effective_jobs": _normalize_effective_jobs(effective_jobs),
        "cache_temperature": _normalize_cache_temperature(cache_temperature),
        "configuration": _normalize_configuration(configuration),
    }


_LEGACY_MISSING = object()


def _comparability_value(run: dict[str, Any], field: str) -> Any:
    """A comparability factor, or _LEGACY_MISSING on pre-key records.

    Unified reading: the `comparability_key` wins when present; legacy
    records fall back to the top-level field and then to
    `initial_resources` (limits class, cores, memory, governor).
    """
    key = run.get("comparability_key")
    if isinstance(key, dict) and field in key:
        return key[field]
    if field in run:
        return run[field]
    resources = run.get("initial_resources") or {}
    if field == "limits_class" and "limits" in resources:
        raw = str(resources.get("limits") or UNKNOWN).strip()
        return raw.split()[0] if raw else UNKNOWN
    if field in resources:
        return resources[field]
    return _LEGACY_MISSING


def _is_concurrent_trial(run: dict[str, Any]) -> bool:
    return run.get("concurrent_trial") is True


def duration_fields(phases: list[dict[str, Any]], wall_ms: Any = None) -> dict[str, Any]:
    """Separate wall time from accumulated phase work for one run.

    `total_duration_ms` stays as the compatible alias of
    `accumulated_work_ms`; overlap is accumulated minus wall when both
    are known (negative values mean idle gaps between serial phases).
    """
    accumulated = comparable_total_ms(phases)
    wall: Any = UNKNOWN
    if isinstance(wall_ms, int) and not isinstance(wall_ms, bool) and wall_ms >= 0:
        wall = wall_ms
    else:
        span = _phase_span_wall_ms(phases)
        if span is not None:
            wall = span
    return {
        "accumulated_work_ms": accumulated,
        "wall_duration_ms": wall,
        "overlap_ms": (accumulated - wall) if isinstance(wall, int) else UNKNOWN,
    }


def _git_info_from_cwd() -> dict[str, str]:
    def _run_git(args: list[str]) -> str:
        try:
            proc = subprocess.run(
                ["git", *args],
                capture_output=True,
                text=True,
                check=True,
            )
            return proc.stdout.strip()
        except (OSError, subprocess.CalledProcessError):
            return ""

    sha = _run_git(["rev-parse", "HEAD"]) or "0000000"
    branch = _run_git(["rev-parse", "--abbrev-ref", "HEAD"]) or "HEAD"
    return {
        "sha": sha,
        "short": sha[:7],
        "branch": branch,
        "base_commit": "",
    }


def _parse_output_counts(text: str) -> tuple[int, int, int, int, list[str]]:
    """Extract (passed, failed, ignored, explicit_skips, failure_lines) from command output."""
    passed = 0
    failed = 0
    ignored = 0
    for match in CARGO_TEST_SUMMARY_RE.finditer(text):
        passed += int(match.group(1))
        failed += int(match.group(2))
        ignored += int(match.group(3))

    explicit_skips = sum(1 for line in text.splitlines() if EXPLICIT_SKIP_LINE_RE.match(line))

    failure_lines = [
        redact_text(line.strip())
        for line in text.splitlines()
        if line.strip().startswith("error") or "FAILED" in line or "panicked at" in line
    ][:10]
    return (passed, failed, ignored, explicit_skips, failure_lines)


def _classify_command_outcome(
    exit_code: int,
    passed: int,
    failed: int,
    ignored: int,
    explicit_skips: int,
    skip_from_file: bool,
) -> tuple[str, int]:
    """Classify one executed command under the shared omission policy (HSP-495).

    The same policy applies in full mode (here) and selective mode
    (`scripts/test-affected.sh` + the planner's `check-omissions`), so both
    produce the same verdict for the same executed evidence:

    - exit 77 with a declared skip (skip status file or an explicit
      marker in the output) is NOT_RUN; a bare exit 77 is BLOCKED (the
      command was attempted and the environment prevented it).
    - Any other non-zero exit is FAILED, and a log claiming failures
      under exit 0 is a contradiction: FAILED, never accredited.
    - Exit 0 with a skip status file or any explicit
      `NOT_RUN:`/`SKIPPED`/`SKIP:` marker is NOT_RUN -- even when some
      tests passed (a mixture of success and omission never accredits a
      mandatory guarantee). Whether an optional guarantee may still
      accredit delivery is the verdict helper's decision, not this
      classifier's.
    - Exit 0 with no executed test and only cargo `ignored` counts is
      NOT_RUN: nothing ran.
    - Exit 0 with executed tests and only cargo `ignored` counts is
      PASSED: those counts are `#[ignore]` attributes the toolchain
      itself declared in the binary, so they are optional omissions.
      They stay visible in the NOT_RUN counters; they never count as
      executed guarantees. Selective mode additionally verifies each
      ignored name against the toolchain declaration; full mode has no
      plan to verify against and trusts cargo's own count. Explicit
      markers are never optional under this bullet.
    """
    not_run_count = ignored + explicit_skips
    if exit_code == 77:
        if skip_from_file or explicit_skips > 0:
            return "NOT_RUN", max(1, not_run_count)
        return "BLOCKED", not_run_count
    if exit_code != 0 or failed > 0:
        return "FAILED", not_run_count
    if skip_from_file or explicit_skips > 0:
        return "NOT_RUN", max(1, not_run_count)
    if passed == 0 and ignored > 0:
        return "NOT_RUN", max(1, not_run_count)
    return "PASSED", not_run_count


def _parse_cargo_log_counts(log_path: Path) -> tuple[int, int, int, int, list[str]]:
    if not log_path.is_file():
        return (0, 0, 0, 0, [])
    try:
        text = log_path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return (0, 0, 0, 0, [])

    passed, failed, ignored, explicit_skips, failure_lines = _parse_output_counts(text)
    return (passed, failed, ignored, explicit_skips, failure_lines)


def build_run_from_test_affected(
    report_path: Path,
    logs_dir: Path | None = None,
    recorded_at: str | None = None,
    initial_resources: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Convert a `scripts/test-affected.py` report JSON into `hodei.test-cost-history/v1`."""
    data = json.loads(report_path.read_text(encoding="utf-8"))
    repo = data.get("repository", {})
    base = repo.get("base", {})
    sha = str(repo.get("commit") or "0000000")
    crates = [str(c.get("name", "")) for c in data.get("affected_crates", []) if c.get("name")]
    selected_suite = f"test-affected ({', '.join(crates)})" if crates else "test-affected (none)"

    phases: list[dict[str, Any]] = []
    failures: list[dict[str, Any]] = []
    # Tests and gates are different units: `test_counts` only counts tests
    # parsed from cargo logs, and `gate_counts` only counts gates.
    total_passed = 0
    total_failed = 0
    total_ignored = 0
    gate_counts = {"PASSED": 0, "FAILED": 0, "NOT_RUN": 0}
    gate_guarantees: list[dict[str, Any]] = []

    # Grouped compile-once phases (HSP-348): recorded once per compile_plan
    # group so compile/link cost is never double-counted across dependent gates.
    failed_compile_groups: set[str] = set()
    for cp in data.get("compile_plan", []):
        cp_group = str(cp.get("group") or "default")
        cp_stage = f"compile_plan:{cp_group}"
        cp_measured = cp.get("phases")
        cp_status_raw = cp.get("status")
        if isinstance(cp_measured, list) and cp_measured:
            for item in cp_measured:
                item_phase = _normalize_phase(str(item.get("phase", "compile")))
                item_status = _normalize_status(str(item.get("status", "NOT_RUN")))
                if item_status == "FAILED":
                    failed_compile_groups.add(cp_group)
                phases.append(
                    _make_phase(
                        name=item_phase,
                        stage=cp_stage,
                        duration_ms=int(item.get("duration_ms") or 0),
                        status=item_status,
                        cpu_user_ms=item.get("cpu_user_ms", UNKNOWN),
                        cpu_sys_ms=item.get("cpu_sys_ms", UNKNOWN),
                        max_rss_kib=item.get("max_rss_kib", UNKNOWN),
                    )
                )
        elif cp_status_raw:
            cp_status = _normalize_status(str(cp_status_raw))
            if cp_status == "FAILED":
                failed_compile_groups.add(cp_group)
            phases.append(
                _make_phase(
                    name="compile",
                    stage=cp_stage,
                    duration_ms=int(cp.get("duration_ms") or 0),
                    status=cp_status,
                    cpu_user_ms=cp.get("cpu_user_ms", UNKNOWN),
                    cpu_sys_ms=cp.get("cpu_sys_ms", UNKNOWN),
                    cpu_pct=cp.get("cpu_pct", UNKNOWN),
                    max_rss_kib=cp.get("max_rss_kib", UNKNOWN),
                )
            )

    for gate in data.get("gates", []):
        gate_name = str(gate.get("gate", "unknown"))
        kind = str(gate.get("kind", "execution"))
        status = _normalize_status(str(gate.get("status", "NOT_RUN")))

        log_failures: list[str] = []
        log_passed = 0
        log_failed = 0
        log_not_run = 0
        if logs_dir is not None:
            safe_gate = gate_name.replace(":", "_")
            log_file = logs_dir / f"{safe_gate}.log"
            log_passed, log_failed, log_ignored, log_explicit, log_failures = _parse_cargo_log_counts(log_file)
            log_not_run = log_ignored + log_explicit
            total_passed += log_passed
            total_failed += log_failed
            total_ignored += log_not_run
            # Same omission policy as the full-mode classifier
            # (_classify_command_outcome): an explicit marker downgrades a
            # PASS even when other tests passed (mixture), an ignored-only
            # run executed nothing, and failures claimed under a PASS are a
            # contradiction. Cargo `ignored` alone never downgrades.
            if status == "PASSED" and log_failed > 0:
                status = "FAILED"
            elif status == "PASSED" and (log_explicit > 0 or (log_passed == 0 and log_not_run > 0)):
                status = "NOT_RUN"
            elif status == "BLOCKED" and log_explicit > 0:
                # Same exit-77 policy as the full-mode classifier: a bare
                # 77 is BLOCKED, but a declared skip is NOT_RUN (HSP-505).
                status = "NOT_RUN"

        gate_counts[status] = gate_counts.get(status, 0) + 1
        gate_mandatory = bool(gate.get("mandatory", True))
        gate_guarantees.append(
            {
                "name": gate_name,
                "status": status,
                "mandatory": gate_mandatory,
            }
        )

        measured = gate.get("phases")
        if isinstance(measured, list) and measured:
            # Real per-phase measurements: compile, link and execution apart.
            for item in measured:
                item_phase = _normalize_phase(str(item.get("phase", "execution")))
                item_status = _normalize_status(str(item.get("status", "NOT_RUN")))
                if item_phase == "execution" and status in ("NOT_RUN", "FAILED", "BLOCKED") and item_status == "PASSED":
                    item_status = status
                elif item_phase == "execution" and status == "NOT_RUN" and item_status == "BLOCKED":
                    # Declared exit 77 reclassified above: the phase keeps
                    # the gate's NOT_RUN meaning, not the bare BLOCKED.
                    item_status = status
                phases.append(
                    _make_phase(
                        name=item_phase,
                        stage=gate_name,
                        duration_ms=int(item.get("duration_ms") or 0),
                        status=item_status,
                        cpu_user_ms=item.get("cpu_user_ms", UNKNOWN),
                        cpu_sys_ms=item.get("cpu_sys_ms", UNKNOWN),
                        max_rss_kib=item.get("max_rss_kib", UNKNOWN),
                        mandatory=gate_mandatory,
                        skip_legitimate=(not gate_mandatory and item_status == "NOT_RUN"),
                    )
                )
            if status == "FAILED" and gate.get("compile_group") in failed_compile_groups:
                phase_name = "compile"
            else:
                phase_name = _normalize_phase(str(measured[-1].get("phase", "execution")))
        else:
            # No phase breakdown in the report: one phase by kind, resources UNKNOWN
            # unless the gate carries them.
            phase_name = _classify_gate_phase(gate_name, kind)
            phases.append(
                _make_phase(
                    name=phase_name,
                    stage=gate_name,
                    duration_ms=int(gate.get("duration_ms") or 0),
                    status=status,
                    cpu_user_ms=gate.get("cpu_user_ms", UNKNOWN),
                    cpu_sys_ms=gate.get("cpu_sys_ms", UNKNOWN),
                    cpu_pct=gate.get("cpu_pct", UNKNOWN),
                    max_rss_kib=gate.get("max_rss_kib", UNKNOWN),
                    mandatory=gate_mandatory,
                    skip_legitimate=(not gate_mandatory and status == "NOT_RUN"),
                )
            )

        if status == "FAILED":
            summary = "; ".join(log_failures) if log_failures else str(gate.get("note", "gate failed"))
            failures.append(
                {
                    "stage": redact_text(gate_name),
                    "phase": phase_name,
                    "exit_code": gate.get("exit_code"),
                    "summary": redact_text(summary),
                }
            )

    if failed_compile_groups and not failures:
        for cp in data.get("compile_plan", []):
            cp_group = str(cp.get("group") or "default")
            if cp_group in failed_compile_groups:
                failures.append(
                    {
                        "stage": redact_text(f"compile_plan:{cp_group}"),
                        "phase": "compile",
                        "exit_code": cp.get("exit_code"),
                        "summary": redact_text(str(cp.get("note") or "compile_plan failed")),
                    }
                )

    ts = recorded_at or datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    run_id = f"{ts.replace(':', '').replace('-', '')}-{sha[:7]}"
    resources = initial_resources or collect_initial_resources(limits=str(data.get("limits") or UNKNOWN))

    verdict = evaluate_delivery_verdict(
        gate_guarantees,
        extra_failed=bool(failed_compile_groups),
        mode=str(data.get("mode") or "run"),
        strict_delivery=True,
    )

    payload: dict[str, Any] = {
        "schema": SCHEMA,
        "run_id": run_id,
        "recorded_at": ts,
        "mode": str(data.get("mode") or "run"),
        "commit": {
            "sha": sha,
            "short": sha[:7],
            "branch": str(repo.get("branch") or "HEAD"),
            "base_commit": str(base.get("commit") or ""),
        },
        "selected_suite": selected_suite,
        "delivery_verdict": verdict,
        "phases": phases,
        "phase_summary": summarize_run_phases(phases),
        "total_duration_ms": comparable_total_ms(phases),
        **duration_fields(phases, data.get("wall_duration_ms")),
        "comparability_key": comparability_key_for(
            selected_suite=selected_suite,
            mode=str(data.get("mode") or "run"),
            counts_unit="tests",
            resources=resources,
            effective_jobs=data.get("effective_jobs", data.get("parallelism", UNKNOWN)),
            cache_temperature=data.get("cache_temperature", "unknown"),
            configuration=data.get("configuration", UNKNOWN),
        ),
        "concurrent_trial": bool(data.get("concurrent_trial", False)),
        "counts_unit": "tests",
        "test_counts": {
            "PASSED": total_passed,
            "FAILED": total_failed,
            "NOT_RUN": total_ignored,
        },
        "gate_counts": gate_counts,
        "initial_resources": resources,
        "failures": failures,
    }
    if data.get("wall_duration_ms") is not None:
        payload["wall_duration_ms"] = max(0, int(data["wall_duration_ms"]))
    return sanitize_value(payload)


def build_run_from_perf_lab(
    report_path: Path,
    recorded_at: str | None = None,
) -> dict[str, Any]:
    """Convert a `perf-lab-*.json` report into `hodei.test-cost-history/v1`.

    Seeding time is recorded under `setup` and `seeding`, and NEVER counted as throughput.
    """
    data = json.loads(report_path.read_text(encoding="utf-8"))
    meta = data.get("meta", {})
    host_state = data.get("host_state", {})
    sha = str(meta.get("commit") or "0000000")
    profile = str(meta.get("profile") or "default")
    started_at = recorded_at or str(meta.get("started_at") or datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"))

    seed_ms = 0
    assets_total = 0
    evidence_total = 0
    seed_modes: set[str] = set()
    for replica in data.get("replicas", []):
        seeds = replica.get("seeds", {})
        seed_modes.add("reused" if seeds.get("mode") == "reused" else "fresh")
        if seeds.get("mode") == "reused":
            # A reused seed costs only the mount; nothing was created, so no
            # assets or evidence are attributed to this run.
            seed_ms += int(round(float(seeds.get("mount_seconds") or 0.0) * 1000))
        else:
            seed_ms += int(round(float(seeds.get("catalog_bulk_seconds") or 0.0) * 1000))
            seed_ms += int(round(float(seeds.get("evidence_seconds") or 0.0) * 1000))
            assets_total += int(seeds.get("catalog_assets") or 0)
            evidence_total += int(seeds.get("evidence") or 0)

    agg = data.get("aggregate", {})
    workload_duration_ms = 0
    workload_throughput: dict[str, Any] = {}
    max_rss: Any = UNKNOWN
    for workload_name, stats in sorted(agg.items()):
        rps = stats.get("throughput_rps_median")
        if rps is not None:
            workload_throughput[workload_name] = float(rps)
        if "duration_ms" in stats and stats["duration_ms"] is not None:
            workload_duration_ms += int(stats["duration_ms"])
        if "peak_rss_kib_max" in stats and stats["peak_rss_kib_max"] is not None:
            current_rss = int(stats["peak_rss_kib_max"])
            max_rss = current_rss if max_rss == UNKNOWN else max(int(max_rss), current_rss)

    replica_failures = data.get("replica_failures", [])
    skips = data.get("skips_declared", [])
    replicas_completed = int(meta.get("replicas_completed") or 0)
    replicas_requested = int(meta.get("replicas_requested") or 0)

    phases = [
        _make_phase(
            name="setup",
            stage="seeding",
            duration_ms=seed_ms,
            status="PASSED" if replicas_completed > 0 else "NOT_RUN",
            counted_in_total=False,
        ),
        _make_phase(
            name="execution",
            stage=f"perf-lab:{profile}",
            duration_ms=workload_duration_ms,
            status="FAILED" if replica_failures else ("PASSED" if replicas_completed > 0 else "NOT_RUN"),
            max_rss_kib=max_rss,
        ),
    ]

    failures = [
        {
            "stage": f"perf-lab:{profile}",
            "phase": "execution",
            "exit_code": None,
            "summary": redact_text(json.dumps(f, ensure_ascii=False)),
        }
        for f in replica_failures
    ]

    run_id = f"{started_at.replace(':', '').replace('-', '')}-{sha[:7]}"
    resources = collect_initial_resources(limits=f"perf-lab:{profile}", host_override=host_state)

    return sanitize_value(
        {
            "schema": SCHEMA,
            "run_id": run_id,
            "recorded_at": started_at,
            "mode": "lab",
            "commit": {
                "sha": sha,
                "short": sha[:7],
                "branch": "HEAD",
                "base_commit": "",
            },
            "selected_suite": f"perf-lab:{profile}",
            "phases": phases,
            "phase_summary": summarize_run_phases(phases),
            # Seeding is setup, not workload: it never enters the comparable total.
            "total_duration_ms": comparable_total_ms(phases),
            **duration_fields(phases, data.get("wall_duration_ms", meta.get("wall_duration_ms"))),
            "comparability_key": comparability_key_for(
                selected_suite=f"perf-lab:{profile}",
                mode="lab",
                counts_unit="replicas",
                resources=resources,
                effective_jobs=meta.get("effective_jobs", meta.get("parallelism", UNKNOWN)),
                cache_temperature=meta.get("cache_temperature", "unknown"),
                configuration=meta.get("configuration", UNKNOWN),
            ),
            "concurrent_trial": bool(meta.get("concurrent_trial", data.get("concurrent_trial", False))),
            "counts_unit": "replicas",
            "test_counts": {
                "PASSED": replicas_completed,
                "FAILED": len(replica_failures),
                "NOT_RUN": max(0, replicas_requested - replicas_completed) + len(skips),
            },
            "initial_resources": resources,
            "failures": failures,
            "seeding": {
                "duration_ms": seed_ms,
                "mode": "reused" if seed_modes == {"reused"} else ("fresh" if seed_modes == {"fresh"} else "mixed" if seed_modes else UNKNOWN),
                "counted_in_total": False,
                "catalog_assets": assets_total,
                "evidence": evidence_total,
                "counted_as_throughput": False,
            },
            "throughput": {
                "workloads_rps": workload_throughput,
                "excludes_seeding": True,
            },
        }
    )


STAMP_NAME = ".pipeline-start.json"


def _now_ms(args: argparse.Namespace | None = None) -> int:
    override = getattr(args, "now_ms", None) if args is not None else None
    if override is not None:
        return int(override)
    return int(datetime.now(timezone.utc).timestamp() * 1000)


def _read_stamp(path: Path) -> dict[str, Any] | None:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if not isinstance(data, dict) or not isinstance(data.get("started_at_ms"), int):
        return None
    return data


def _iso_from_ms(value: int) -> str:
    return datetime.fromtimestamp(value / 1000.0, tz=timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _read_recorded_phases(path: Path | None) -> list[dict[str, Any]]:
    if path is None or not path.is_file():
        return []
    records: list[dict[str, Any]] = []
    try:
        for line in path.read_text(encoding="utf-8").splitlines():
            line = line.strip()
            if not line:
                continue
            item = json.loads(line)
            if isinstance(item, dict):
                records.append(item)
    except (OSError, ValueError):
        return records
    return records


def _append_recorded_phase(path: Path, record: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    payload = json.dumps(sanitize_value(record), ensure_ascii=False) + "\n"
    with open(path, "a", encoding="utf-8") as handle:
        if fcntl is not None:
            fcntl.flock(handle.fileno(), fcntl.LOCK_EX)
        try:
            handle.write(payload)
            handle.flush()
        finally:
            if fcntl is not None:
                fcntl.flock(handle.fileno(), fcntl.LOCK_UN)


def _skip_status_file_is_not_run(path: Path | None) -> bool:
    if path is None or not path.is_file():
        return False
    try:
        content = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return False
    return any(EXPLICIT_SKIP_LINE_RE.match(line) for line in content.splitlines())


def measure_command(
    command: list[str],
    stage: str,
    phase: str,
    skip_status_file: Path | None = None,
    cwd: Path | None = None,
    stream_output: bool = True,
    mandatory: bool = True,
    strict_delivery: bool = False,
) -> tuple[int, dict[str, Any]]:
    """Run a command, measure wall time + CPU/RSS via wait4, and apply the unified verdict."""
    start = time.monotonic()
    started_epoch_ms = int(time.time() * 1000)
    proc = subprocess.Popen(
        command,
        cwd=str(cwd) if cwd is not None else None,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        bufsize=1,
    )
    chunks: list[str] = []
    if proc.stdout is not None:
        for line in proc.stdout:
            chunks.append(line)
            if stream_output:
                sys.stdout.write(line)
                sys.stdout.flush()
        proc.stdout.close()

    cpu_user_ms: int | str = UNKNOWN
    cpu_sys_ms: int | str = UNKNOWN
    max_rss_kib: int | str = UNKNOWN
    try:
        _, wait_status, rusage = os.wait4(proc.pid, 0)
        exit_code = os.waitstatus_to_exitcode(wait_status)
        proc.returncode = exit_code
        cpu_user_ms = int(round(rusage.ru_utime * 1000.0))
        cpu_sys_ms = int(round(rusage.ru_stime * 1000.0))
        # On Linux ru_maxrss is in KiB; on macOS it is in bytes.
        max_rss_kib = int(rusage.ru_maxrss // 1024) if sys.platform == "darwin" else int(rusage.ru_maxrss)
    except (AttributeError, ChildProcessError, OSError):
        exit_code = proc.wait()

    duration_ms = max(0, int(round((time.monotonic() - start) * 1000.0)))
    combined = "".join(chunks)
    passed, failed, ignored, explicit_skips, failure_lines = _parse_output_counts(combined)
    skip_from_file = _skip_status_file_is_not_run(skip_status_file)
    status, not_run_count = _classify_command_outcome(
        exit_code, passed, failed, ignored, explicit_skips, skip_from_file
    )

    verdict = evaluate_delivery_verdict(
        [{"name": stage, "status": status, "mandatory": mandatory}],
        strict_delivery=strict_delivery,
    )
    skip_legitimate = (not mandatory) and (status == "NOT_RUN")

    effective_exit = exit_code
    if status == "NOT_RUN":
        if not mandatory and exit_code in (0, 77):
            effective_exit = 0
        elif strict_delivery and verdict["exit_code"] != 0:
            effective_exit = exit_code if exit_code != 0 else verdict["exit_code"]
    elif status == "BLOCKED" and not mandatory:
        # An optional guarantee blocked by the environment is a recorded
        # omission, not a pipeline failure. A mandatory one keeps exit 77.
        effective_exit = 0

    phase_entry = _make_phase(
        name=_normalize_phase(phase),
        stage=stage,
        duration_ms=duration_ms,
        status=status,
        cpu_user_ms=cpu_user_ms,
        cpu_sys_ms=cpu_sys_ms,
        max_rss_kib=max_rss_kib,
        duration_measured=True,
        mandatory=mandatory,
        skip_legitimate=skip_legitimate,
        started_at_ms=started_epoch_ms,
        ended_at_ms=int(time.time() * 1000),
    )
    record: dict[str, Any] = {
        **phase_entry,
        "exit_code": exit_code,
        "delivery_verdict": verdict,
        "counts": {
            "PASSED": passed,
            "FAILED": failed,
            "NOT_RUN": not_run_count,
        },
        "failure_summary": "; ".join(failure_lines) if status == "FAILED" and failure_lines else "",
    }
    return effective_exit, sanitize_value(record)


def build_run_from_pipeline_args(
    args: argparse.Namespace,
    stamp: dict[str, Any] | None = None,
    recorded_phases: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    """Build a run record from a pipeline stage or accumulated per-phase measurements.

    Duration and status are REAL: when per-phase measurements exist (from `measure`),
    compile/build, setup, link, and execution phases are kept separate with their real
    wall time, CPU/RSS, and NOT_RUN status for skipped stages. Otherwise, the duration
    is the wall time since the start stamp, and `--status auto` means "this stage was
    reached", which a pipeline only does when every earlier stage passed. A run with no
    readable stamp and no measured phases has an unmeasured duration and is never
    reported as PASSED.
    """
    git_info = _git_info_from_cwd()
    sha = args.commit or (stamp or {}).get("sha") or git_info["sha"]
    branch = args.branch or (stamp or {}).get("branch") or git_info["branch"]
    now_ms = _now_ms(args)
    ts = args.recorded_at or _iso_from_ms(now_ms)

    phases: list[dict[str, Any]] = []
    failures: list[dict[str, Any]] = []
    observed_tests = {"PASSED": 0, "FAILED": 0, "NOT_RUN": 0}
    wall_duration_ms: int | None = None
    if stamp is not None:
        wall_duration_ms = max(0, now_ms - int(stamp["started_at_ms"]))

    if recorded_phases:
        for item in recorded_phases:
            item_status = _normalize_status(str(item.get("status") or "NOT_RUN"))
            item_mandatory = bool(item.get("mandatory", True))
            phase_obj = _make_phase(
                name=str(item.get("name") or item.get("phase") or "execution"),
                stage=str(item.get("stage") or args.stage),
                duration_ms=int(item.get("duration_ms") or 0),
                status=item_status,
                cpu_user_ms=item.get("cpu_user_ms", UNKNOWN),
                cpu_sys_ms=item.get("cpu_sys_ms", UNKNOWN),
                cpu_pct=item.get("cpu_pct", UNKNOWN),
                max_rss_kib=item.get("max_rss_kib", UNKNOWN),
                counted_in_total=bool(item.get("counted_in_total", True)),
                duration_measured=bool(item.get("duration_measured", True)),
                mandatory=item_mandatory,
                skip_legitimate=(not item_mandatory and item_status == "NOT_RUN"),
                started_at_ms=item.get("started_at_ms"),
                ended_at_ms=item.get("ended_at_ms"),
            )
            phases.append(phase_obj)
            item_counts = item.get("counts")
            if isinstance(item_counts, dict):
                for key in COUNT_STATUSES:
                    observed_tests[key] += max(0, int(item_counts.get(key) or 0))
            if phase_obj["status"] == "FAILED":
                failures.append(
                    {
                        "stage": phase_obj["stage"],
                        "phase": phase_obj["name"],
                        "exit_code": item.get("exit_code"),
                        "summary": redact_text(str(item.get("failure_summary") or "stage failed")),
                    }
                )

        passed = args.passed if args.passed is not None else sum(1 for p in phases if p["status"] == "PASSED")
        failed = args.failed if args.failed is not None else sum(1 for p in phases if p["status"] == "FAILED")
        not_run = args.not_run if args.not_run is not None else sum(1 for p in phases if p["status"] == "NOT_RUN")
    else:
        measured = stamp is not None
        if measured:
            duration_ms = wall_duration_ms or 0
        else:
            duration_ms = max(0, int(args.duration_ms or 0))
            measured = bool(args.duration_ms)

        raw_status = str(args.status)
        if raw_status.lower() == "auto":
            status = "PASSED" if stamp is not None else "NOT_RUN"
        else:
            status = _normalize_status(raw_status)

        skip_file_arg = getattr(args, "skip_status_file", "")
        if skip_file_arg and status == "PASSED" and _skip_status_file_is_not_run(Path(skip_file_arg)):
            status = "NOT_RUN"

        phase = _make_phase(
            name=_normalize_phase(args.phase),
            stage=args.stage,
            duration_ms=duration_ms,
            status=status,
            cpu_user_ms=args.cpu_user_ms,
            cpu_sys_ms=args.cpu_sys_ms,
            cpu_pct=args.cpu_pct,
            max_rss_kib=args.max_rss_kib,
            duration_measured=measured,
            mandatory=True,
        )
        phases = [phase]

        if status == "FAILED":
            failures.append(
                {
                    "stage": redact_text(args.stage),
                    "phase": phase["name"],
                    "exit_code": args.exit_code,
                    "summary": redact_text(args.failure_summary or "stage failed"),
                }
            )

        passed = args.passed if args.passed is not None else (1 if status == "PASSED" else 0)
        failed = args.failed if args.failed is not None else (1 if status == "FAILED" else 0)
        not_run = args.not_run if args.not_run is not None else (1 if status == "NOT_RUN" else 0)

    verdict = evaluate_delivery_verdict(
        [
            {
                "name": p["stage"],
                "status": p["status"],
                "mandatory": bool(p.get("mandatory", True)),
            }
            for p in phases
        ],
        mode="run",
        strict_delivery=True,
    )

    # Comparability factors: explicit record flags win, then the start
    # stamp (pipeline-start), then UNKNOWN/unknown -- never invented.
    stamp = stamp or {}
    effective_jobs = getattr(args, "effective_jobs", UNKNOWN)
    if effective_jobs == UNKNOWN and stamp.get("effective_jobs") is not None:
        effective_jobs = stamp.get("effective_jobs")
    cache_temperature = getattr(args, "cache_temperature", "unknown")
    if _normalize_cache_temperature(cache_temperature) == "unknown" and stamp.get("cache_temperature"):
        cache_temperature = stamp.get("cache_temperature")
    configuration = getattr(args, "configuration", UNKNOWN)
    if configuration == UNKNOWN and stamp.get("configuration"):
        configuration = stamp.get("configuration")
    limits_value = getattr(args, "limits", UNKNOWN) or UNKNOWN
    if limits_value == UNKNOWN and stamp.get("limits"):
        limits_value = stamp.get("limits")
    concurrent_trial = bool(getattr(args, "concurrent_trial", False) or stamp.get("concurrent_trial", False))
    selected_suite = args.suite or f"pipeline:{args.stage}"
    resources = collect_initial_resources(limits=limits_value)

    run_id = f"{ts.replace(':', '').replace('-', '')}-{sha[:7]}"
    payload: dict[str, Any] = {
        "schema": SCHEMA,
        "run_id": run_id,
        "recorded_at": ts,
        "mode": "pipeline",
        "commit": {
            "sha": sha,
            "short": sha[:7],
            "branch": branch,
            "base_commit": "",
        },
        "selected_suite": selected_suite,
        "delivery_verdict": verdict,
        "phases": phases,
        "phase_summary": summarize_run_phases(phases),
        "total_duration_ms": comparable_total_ms(phases),
        **duration_fields(phases, wall_duration_ms),
        "comparability_key": comparability_key_for(
            selected_suite=selected_suite,
            mode="pipeline",
            counts_unit="stages",
            resources=resources,
            effective_jobs=effective_jobs,
            cache_temperature=cache_temperature,
            configuration=configuration,
        ),
        "concurrent_trial": concurrent_trial,
        "counts_unit": "stages",
        "test_counts": {
            "PASSED": passed,
            "FAILED": failed,
            "NOT_RUN": not_run,
        },
        "initial_resources": resources,
        "failures": failures,
    }
    if any(observed_tests.values()):
        payload["observed_test_counts"] = observed_tests
    return sanitize_value(payload)


def validate_run(run: dict[str, Any]) -> list[str]:
    """Validate a run record against `hodei.test-cost-history/v1`. Returns error list."""
    errors: list[str] = []
    if run.get("schema") != SCHEMA:
        errors.append(f"invalid schema: expected {SCHEMA}, got {run.get('schema')!r}")

    for field in ("run_id", "recorded_at", "mode", "selected_suite"):
        if not isinstance(run.get(field), str) or not run[field]:
            errors.append(f"missing or invalid string field: {field}")

    commit = run.get("commit")
    if not isinstance(commit, dict) or not commit.get("sha"):
        errors.append("missing commit.sha")

    if run.get("counts_unit") not in VALID_COUNT_UNITS:
        errors.append(f"counts_unit must be one of {VALID_COUNT_UNITS}, got {run.get('counts_unit')!r}")

    counts = run.get("test_counts")
    if not isinstance(counts, dict):
        errors.append("missing test_counts")
    else:
        for key in COUNT_STATUSES:
            if not isinstance(counts.get(key), int) or counts[key] < 0:
                errors.append(f"invalid test_counts.{key}")

    phases = run.get("phases")
    if not isinstance(phases, list):
        errors.append("phases must be a list")
    else:
        for idx, phase in enumerate(phases):
            if phase.get("name") not in VALID_PHASES:
                errors.append(f"phases[{idx}].name invalid: {phase.get('name')!r}")
            if phase.get("status") not in VALID_STATUSES:
                errors.append(f"phases[{idx}].status invalid: {phase.get('status')!r}")
            if not isinstance(phase.get("counted_in_total"), bool):
                errors.append(f"phases[{idx}].counted_in_total must be a bool")
            for res_key in ("cpu_user_ms", "cpu_sys_ms", "cpu_pct", "max_rss_kib"):
                val = phase.get(res_key)
                if val != UNKNOWN and not isinstance(val, (int, float)):
                    errors.append(f"phases[{idx}].{res_key} must be number or UNKNOWN")

        if all(isinstance(p, dict) for p in phases) and isinstance(run.get("total_duration_ms"), int):
            expected = sum(
                int(p.get("duration_ms") or 0) for p in phases if p.get("counted_in_total", True)
            )
            if run["total_duration_ms"] != expected:
                errors.append(
                    f"total_duration_ms {run['total_duration_ms']} != sum of counted phases {expected}"
                )
            # HSP-591: accumulated work is the same sum under its own name;
            # wall time is separate and may be smaller (parallel overlap).
            if "accumulated_work_ms" in run and run["accumulated_work_ms"] != expected:
                errors.append(
                    f"accumulated_work_ms {run['accumulated_work_ms']} != sum of counted phases {expected}"
                )

    if "wall_duration_ms" in run:
        wall = run["wall_duration_ms"]
        if wall != UNKNOWN and not (isinstance(wall, int) and not isinstance(wall, bool) and wall >= 0):
            errors.append("wall_duration_ms must be a non-negative int or UNKNOWN")
    if "comparability_key" in run and not isinstance(run["comparability_key"], dict):
        errors.append("comparability_key must be an object")
    if "concurrent_trial" in run and not isinstance(run["concurrent_trial"], bool):
        errors.append("concurrent_trial must be a bool")

    resources = run.get("initial_resources")
    if not isinstance(resources, dict):
        errors.append("missing initial_resources")

    if not isinstance(run.get("failures"), list):
        errors.append("failures must be a list")

    serialized = json.dumps(run)
    for forbidden in FORBIDDEN_KEYS:
        if f'"{forbidden}"' in serialized.lower():
            errors.append(f"forbidden key serialized: {forbidden}")

    return errors


def _is_run_comparable(run: dict[str, Any]) -> bool:
    if run.get("mode") == "plan":
        return False
    if any(not p.get("duration_measured", True) for p in run.get("phases", [])):
        # An unmeasured duration is not a number to compare against.
        return False
    counts = run.get("test_counts", {})
    gate_counts = run.get("gate_counts", {})
    executed = (
        int(counts.get("PASSED", 0))
        + int(counts.get("FAILED", 0))
        + int(gate_counts.get("PASSED", 0))
        + int(gate_counts.get("FAILED", 0))
    )
    return executed > 0


def _limits_class(run: dict[str, Any]) -> str:
    """The kind of limits a run had: `bounded`, `none`, ... or UNKNOWN.

    Only the first word counts: `none (--no-bounded)` and `none (bounded not
    installed)` are the same condition, no resource cap. The
    comparability key, when present, is the authoritative reading.
    """
    key_value = _comparability_value(run, "limits_class")
    if key_value is not _LEGACY_MISSING:
        return str(key_value or UNKNOWN)
    raw = str((run.get("initial_resources") or {}).get("limits") or UNKNOWN).strip()
    return raw.split()[0] if raw else UNKNOWN


def comparability_mismatch(current: dict[str, Any], previous: dict[str, Any]) -> str | None:
    """Why two runs cannot be compared, or None when they can.

    Two durations are comparable only when they measured the same suite in the
    same mode and unit, under the same limits and on the same resources. An
    UNKNOWN limit or resource is never equal to anything, not even UNKNOWN.
    """
    # Every factor is read through the comparability key when present
    # (legacy records fall back to top-level / initial_resources).
    if _comparability_value(current, "selected_suite") != _comparability_value(previous, "selected_suite"):
        return "SUITE_MISMATCH"
    if _comparability_value(current, "mode") != _comparability_value(previous, "mode"):
        return "MODE_MISMATCH"
    if _comparability_value(current, "counts_unit") != _comparability_value(previous, "counts_unit"):
        return "COUNTS_UNIT_MISMATCH"
    if _limits_class(current) == UNKNOWN or _limits_class(current) != _limits_class(previous):
        return "LIMITS_MISMATCH"
    for key in ("cpu_cores", "mem_total_kib"):
        cur_val = _comparability_value(current, key)
        prev_val = _comparability_value(previous, key)
        if cur_val is _LEGACY_MISSING:
            cur_val = UNKNOWN
        if prev_val is _LEGACY_MISSING:
            prev_val = UNKNOWN
        if cur_val == UNKNOWN or prev_val == UNKNOWN or cur_val != prev_val:
            return "RESOURCES_MISMATCH"
    if _is_concurrent_trial(current) or _is_concurrent_trial(previous):
        return "CONCURRENT_TRIAL"
    # HSP-591 factors: governor (effective resource), parallelism,
    # configuration, cache temperature. Both-legacy records (no key
    # anywhere) stay comparable; a declared UNKNOWN never equals.
    factor_reasons = (
        ("cpu_governor", "CPU_GOVERNOR_MISMATCH", lambda v: str(v or UNKNOWN)),
        ("effective_jobs", "PARALLELISM_MISMATCH", lambda v: _normalize_effective_jobs(v)),
        ("configuration", "CONFIGURATION_MISMATCH", lambda v: _normalize_configuration(v)),
        ("cache_temperature", "CACHE_TEMPERATURE_MISMATCH", lambda v: _normalize_cache_temperature(v)),
    )
    for field, reason, normalize in factor_reasons:
        cur_raw = _comparability_value(current, field)
        prev_raw = _comparability_value(previous, field)
        if cur_raw is _LEGACY_MISSING and prev_raw is _LEGACY_MISSING:
            continue
        if cur_raw is _LEGACY_MISSING or prev_raw is _LEGACY_MISSING:
            return reason
        cur_val, prev_val = normalize(cur_raw), normalize(prev_raw)
        unknown_marker = UNKNOWN if field != "cache_temperature" else "unknown"
        if cur_val == unknown_marker or prev_val == unknown_marker or cur_val != prev_val:
            return reason
    return None


def _no_baseline(reason: str) -> dict[str, Any]:
    return {
        "status": "NO_COMPARABLE_BASELINE",
        "reason": reason,
        "baseline_run_id": None,
        "baseline_commit": None,
        # `delta_ms`/`savings_pct` are the accumulated-work figures kept
        # for compatibility; wall figures travel under their own names.
        "delta_ms": None,
        "accumulated_delta_ms": None,
        "wall_delta_ms": None,
        "savings_pct": None,
        "wall_savings_pct": None,
    }


def _run_wall_ms(run: dict[str, Any]) -> Any:
    wall = run.get("wall_duration_ms")
    if isinstance(wall, int) and not isinstance(wall, bool):
        return wall
    span = _phase_span_wall_ms(run.get("phases", []))
    return span if span is not None else UNKNOWN


def _run_accumulated_ms(run: dict[str, Any]) -> int:
    if isinstance(run.get("accumulated_work_ms"), int):
        return int(run["accumulated_work_ms"])
    if isinstance(run.get("total_duration_ms"), int):
        return int(run["total_duration_ms"])
    return comparable_total_ms(run.get("phases", []))


def compute_trends(runs: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Sort runs chronologically and attach comparable baseline comparisons without guessing."""
    ordered = sorted(runs, key=lambda r: (str(r.get("recorded_at", "")), str(r.get("run_id", ""))))
    enriched: list[dict[str, Any]] = []

    for idx, run in enumerate(ordered):
        item = sanitize_value(run)
        comparison = _no_baseline("NOT_EXECUTED")

        if _is_run_comparable(item):
            comparison = _no_baseline("NO_PREVIOUS_RUN")
            first_reason = None
            for prev in reversed(ordered[:idx]):
                if not _is_run_comparable(prev) or prev.get("selected_suite") != item.get("selected_suite"):
                    continue
                mismatch = comparability_mismatch(item, prev)
                if mismatch is None:
                    cur_ms = _run_accumulated_ms(item)
                    base_ms = _run_accumulated_ms(prev)
                    cur_wall = _run_wall_ms(item)
                    base_wall = _run_wall_ms(prev)
                    wall_delta = (cur_wall - base_wall) if isinstance(cur_wall, int) and isinstance(base_wall, int) else None
                    comparison = {
                        "status": "COMPARABLE",
                        "reason": "SAME_SUITE_LIMITS_AND_RESOURCES",
                        "baseline_run_id": prev.get("run_id"),
                        "baseline_commit": prev.get("commit", {}).get("short"),
                        "delta_ms": cur_ms - base_ms,
                        "accumulated_delta_ms": cur_ms - base_ms,
                        "wall_delta_ms": wall_delta,
                        "savings_pct": round(((base_ms - cur_ms) / base_ms) * 100.0, 2) if base_ms > 0 else None,
                        "wall_savings_pct": (
                            round(((base_wall - cur_wall) / base_wall) * 100.0, 2)
                            if wall_delta is not None and isinstance(base_wall, int) and base_wall > 0
                            else None
                        ),
                    }
                    first_reason = None
                    break
                first_reason = first_reason or mismatch
            if first_reason is not None:
                comparison = _no_baseline(first_reason)

        item["phase_summary"] = summarize_run_phases(item.get("phases", []))
        # Read-only derived view: wall and accumulated work stay separate
        # even on legacy records that only carry `total_duration_ms`.
        accumulated = _run_accumulated_ms(item)
        wall = _run_wall_ms(item)
        item["accumulated_work_ms"] = accumulated
        item["wall_duration_ms"] = wall
        item["overlap_ms"] = (accumulated - wall) if isinstance(wall, int) else UNKNOWN
        item["baseline_comparison"] = comparison
        enriched.append(item)

    return enriched


def render_html(runs: list[dict[str, Any]], out_html: Path) -> Path:
    """Render a 100% offline static HTML trend report from local `target/reports` runs."""
    enriched = compute_trends(runs)
    phase_metrics = summarize_phases(enriched)
    safe_json = json.dumps(enriched, indent=2, ensure_ascii=False).replace("</", "<\\/")

    phase_rows_html = []
    for phase_name in VALID_PHASES:
        metrics = phase_metrics[phase_name]
        p50 = f"{metrics['p50_ms']} ms" if metrics["p50_ms"] is not None else "N/A"
        p95 = f"{metrics['p95_ms']} ms" if metrics["p95_ms"] is not None else "N/A"
        cpu_p50 = f"{metrics['cpu_user_p50_ms']} ms" if metrics["cpu_user_p50_ms"] != UNKNOWN else UNKNOWN
        cpu_p95 = f"{metrics['cpu_user_p95_ms']} ms" if metrics["cpu_user_p95_ms"] != UNKNOWN else UNKNOWN
        rss_p95 = f"{metrics['max_rss_p95_kib']} KiB" if metrics["max_rss_p95_kib"] != UNKNOWN else UNKNOWN
        excluded = metrics.get("excluded_concurrent", 0) + metrics.get("excluded_unknown_limits", 0)
        # p50/p95 stay visible next to their sample count even when
        # TOO_FEW_SAMPLES flags them not interpretable; only a bucket
        # with zero included samples reads N/A.
        phase_rows_html.append(
            "<tr>"
            f"<td><code>{html.escape(phase_name)}</code></td>"
            f"<td>{metrics['samples']}</td>"
            f"<td><span class=\"badge badge-not-run\">{metrics['not_run']}</span></td>"
            f"<td>{excluded} <small>({html.escape(', '.join(metrics.get('reasons', [])))})</small></td>"
            f"<td>{html.escape(p50)}</td>"
            f"<td>{html.escape(p95)}</td>"
            f"<td>{html.escape(cpu_p50)} / {html.escape(cpu_p95)}</td>"
            f"<td>{html.escape(rss_p95)}</td>"
            "</tr>"
        )
    phase_metrics_tbody = "\n        ".join(phase_rows_html)

    total_runs = len(enriched)
    latest = enriched[-1] if enriched else None
    latest_commit = html.escape(str(latest["commit"]["short"])) if latest else "N/A"
    latest_suite = html.escape(str(latest["selected_suite"])) if latest else "N/A"
    if latest:
        latest_wall = latest.get("wall_duration_ms")
        wall_text = f"{latest_wall} ms" if isinstance(latest_wall, int) else "UNKNOWN"
        latest_duration = (
            f"wall {wall_text} / accumulated "
            f"{latest.get('accumulated_work_ms', latest.get('total_duration_ms'))} ms"
        )
    else:
        latest_duration = "N/A"

    html_doc = f"""<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Hodei Test Cost History (Offline)</title>
  <style>
    :root {{
      --bg: #0f172a;
      --surface: #1e293b;
      --border: #334155;
      --text: #e2e8f0;
      --muted: #94a3b8;
      --pass: #22c55e;
      --fail: #ef4444;
      --not-run: #f59e0b;
      --accent: #38bdf8;
    }}
    * {{ box-sizing: border-box; }}
    body {{
      margin: 0;
      padding: 24px;
      font-family: ui-sans-serif, system-ui, -apple-system, Segoe UI, Roboto, sans-serif;
      background: var(--bg);
      color: var(--text);
      line-height: 1.5;
    }}
    h1, h2 {{ margin: 0 0 12px 0; }}
    .subtitle {{ color: var(--muted); margin-bottom: 20px; font-size: 0.92rem; }}
    .cards {{
      display: grid;
      grid-template-columns: repeat(auto-fit, minmax(180px, 1fr));
      gap: 12px;
      margin-bottom: 24px;
    }}
    .card {{
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 8px;
      padding: 12px 14px;
    }}
    .card .label {{ color: var(--muted); font-size: 0.8rem; text-transform: uppercase; }}
    .card .value {{ font-size: 1.25rem; font-weight: 700; margin-top: 4px; }}
    .panel {{
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 8px;
      padding: 16px;
      margin-bottom: 20px;
      overflow-x: auto;
    }}
    table {{ width: 100%; border-collapse: collapse; font-size: 0.88rem; }}
    th, td {{
      text-align: left;
      padding: 8px 10px;
      border-bottom: 1px solid var(--border);
      vertical-align: top;
    }}
    th {{ color: var(--muted); font-weight: 600; }}
    .badge {{
      display: inline-block;
      padding: 2px 7px;
      border-radius: 999px;
      font-size: 0.75rem;
      font-weight: 600;
    }}
    .badge-pass {{ background: rgba(34,197,94,0.18); color: var(--pass); }}
    .badge-fail {{ background: rgba(239,68,68,0.18); color: var(--fail); }}
    .badge-not-run {{ background: rgba(245,158,11,0.18); color: var(--not-run); }}
    .badge-unknown {{ background: rgba(148,163,184,0.18); color: var(--muted); }}
    code {{ font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 0.84em; }}
    .controls {{ display: flex; gap: 12px; margin-bottom: 12px; align-items: center; }}
    select {{
      background: var(--bg);
      color: var(--text);
      border: 1px solid var(--border);
      border-radius: 6px;
      padding: 6px 10px;
    }}
  </style>
</head>
<body>
  <h1>Hodei Test Cost History</h1>
  <div class="subtitle">
    Offline local report generated from <code>target/reports/runs/*.json</code> &middot; No external dependencies &middot; Redacted
  </div>

  <div class="cards">
    <div class="card"><div class="label">Recorded Runs</div><div class="value">{total_runs}</div></div>
    <div class="card"><div class="label">Latest Commit</div><div class="value"><code>{latest_commit}</code></div></div>
    <div class="card"><div class="label">Latest Suite</div><div class="value">{latest_suite}</div></div>
    <div class="card"><div class="label">Latest Wall / Accumulated Work</div><div class="value">{latest_duration}</div></div>
  </div>

  <div class="panel">
    <h2>Duration Trend</h2>
    <p><small>Blue line: wall time only. Hollow orange square: accumulated work only (wall UNKNOWN, not a wall point).</small></p>
    <svg id="trend-svg" width="100%" height="140" viewBox="0 0 800 140" preserveAspectRatio="none"></svg>
  </div>

  <div class="panel">
    <h2>Phase Metrics (p50 / p95 &amp; CPU / RSS)</h2>
    <table>
      <thead>
        <tr>
          <th>Phase</th>
          <th>Measured Samples</th>
          <th>NOT_RUN</th>
          <th>Excluded (concurrent / unknown limits)</th>
          <th>Wall p50</th>
          <th>Wall p95</th>
          <th>CPU User p50 / p95</th>
          <th>Max RSS p95</th>
        </tr>
      </thead>
      <tbody>
        {phase_metrics_tbody}
      </tbody>
    </table>
  </div>

  <div class="panel">
    <div class="controls">
      <h2 style="margin:0;">Runs</h2>
      <label for="suite-filter">Suite:</label>
      <select id="suite-filter"><option value="">All suites</option></select>
    </div>
    <table>
      <thead>
        <tr>
          <th>Recorded At</th>
          <th>Commit</th>
          <th>Suite</th>
          <th>Phases (ms)</th>
          <th>Wall / Accumulated work</th>
          <th>Counts (PASSED / FAILED / NOT_RUN)</th>
          <th>CPU / Max RSS</th>
          <th>Initial Resources</th>
          <th>Baseline Comparison</th>
        </tr>
      </thead>
      <tbody id="runs-body"></tbody>
    </table>
  </div>

  <div class="panel">
    <h2>Separated Failures</h2>
    <div id="failures-box"></div>
  </div>

  <script type="application/json" id="hodei-test-cost-history">{safe_json}</script>
  <script>
    (function () {{
      const raw = document.getElementById("hodei-test-cost-history").textContent || "[]";
      const runs = JSON.parse(raw);
      const suiteFilter = document.getElementById("suite-filter");
      const tbody = document.getElementById("runs-body");
      const failuresBox = document.getElementById("failures-box");
      const svg = document.getElementById("trend-svg");

      function esc(v) {{
        return String(v)
          .replace(/&/g, "&amp;")
          .replace(/</g, "&lt;")
          .replace(/>/g, "&gt;")
          .replace(/"/g, "&quot;");
      }}

      const suites = Array.from(new Set(runs.map(r => r.selected_suite))).sort();
      suites.forEach(s => {{
        const opt = document.createElement("option");
        opt.value = s;
        opt.textContent = s;
        suiteFilter.appendChild(opt);
      }});

      function accumMs(r) {{
        return r.accumulated_work_ms ?? r.total_duration_ms ?? 0;
      }}

      function wallMs(r) {{
        return (typeof r.wall_duration_ms === "number") ? r.wall_duration_ms : null;
      }}

      function renderTrend(filtered) {{
        svg.innerHTML = "";
        if (!filtered.length) return;
        // Wall and accumulated work are different magnitudes and are
        // never mixed into one series: the blue line joins wall points
        // only; runs without a wall value get an explicit hollow
        // accumulated-only marker, labelled as not a wall point.
        const maxMs = Math.max(1, ...filtered.map(r => Math.max(wallMs(r) ?? 0, accumMs(r))));
        const w = 800;
        const h = 140;
        const pad = 16;
        const step = filtered.length > 1 ? (w - pad * 2) / (filtered.length - 1) : 0;
        const xAt = (i) => filtered.length > 1 ? pad + i * step : w / 2;
        const yFor = (v) => h - pad - (v / maxMs) * (h - pad * 2);
        const wallPts = filtered.map((r, i) =>
          wallMs(r) === null ? null : `${{xAt(i).toFixed(1)}},${{yFor(wallMs(r)).toFixed(1)}}`
        ).filter(Boolean);
        if (wallPts.length > 1) {{
          svg.innerHTML += `<polyline fill="none" stroke="#38bdf8" stroke-width="2.5" points="${{wallPts.join(" ")}}" />`;
        }}
        filtered.forEach((r, i) => {{
          const wall = wallMs(r);
          if (wall !== null) {{
            svg.innerHTML += `<circle cx="${{xAt(i).toFixed(1)}}" cy="${{yFor(wall).toFixed(1)}}" r="4" fill="#38bdf8"><title>${{esc(r.commit.short)}}: wall ${{wall}} ms, accumulated ${{accumMs(r)}} ms</title></circle>`;
          }} else {{
            svg.innerHTML += `<rect x="${{(xAt(i) - 4).toFixed(1)}}" y="${{(yFor(accumMs(r)) - 4).toFixed(1)}}" width="8" height="8" fill="none" stroke="#f59e0b" stroke-width="2"><title>${{esc(r.commit.short)}}: accumulated ${{accumMs(r)}} ms (wall UNKNOWN; accumulated-only point, not a wall point)</title></rect>`;
          }}
        }});
      }}

      function renderTable(filtered) {{
        tbody.innerHTML = "";
        failuresBox.innerHTML = "";
        const allFailures = [];

        filtered.forEach(r => {{
          const phasesHtml = (r.phases || []).map(p =>
            `<div><code>${{esc(p.name)}}</code> (${{esc(p.stage)}}): ${{p.duration_ms}} ms [${{esc(p.status)}}]</div>`
          ).join("");

          const cpuSet = (r.phases || []).map(p => p.cpu_user_ms).filter(v => v !== "UNKNOWN");
          const rssSet = (r.phases || []).map(p => p.max_rss_kib).filter(v => v !== "UNKNOWN");
          const cpuLabel = cpuSet.length ? `${{cpuSet.reduce((a, b) => a + b, 0)}} ms` : "UNKNOWN";
          const rssLabel = rssSet.length ? `${{Math.max(...rssSet)}} KiB` : "UNKNOWN";

          const tc = r.test_counts || {{}};
          const ir = r.initial_resources || {{}};
          const bc = r.baseline_comparison || {{ status: "NO_COMPARABLE_BASELINE" }};
          const bcHtml = bc.status === "COMPARABLE"
            ? `accum ${{bc.delta_ms >= 0 ? "+" : ""}}${{bc.delta_ms}} ms (${{bc.savings_pct !== null ? bc.savings_pct + "% saved" : "N/A"}}), wall ${{bc.wall_delta_ms === null || bc.wall_delta_ms === undefined ? "UNKNOWN" : (bc.wall_delta_ms >= 0 ? "+" : "") + bc.wall_delta_ms + " ms"}} vs <code>${{esc(bc.baseline_commit)}}</code>`
            : `<span class="badge badge-unknown">NO_COMPARABLE_BASELINE</span> <small>${{esc(bc.reason || "")}}</small>`;

          const tr = document.createElement("tr");
          tr.innerHTML = `
            <td><code>${{esc(r.recorded_at)}}</code></td>
            <td><code>${{esc(r.commit.short)}}</code><br><small>${{esc(r.commit.branch)}}</small></td>
            <td>${{esc(r.selected_suite)}}</td>
            <td>${{phasesHtml}}</td>
            <td>wall: <strong>${{esc(r.wall_duration_ms ?? "UNKNOWN")}} ms</strong><br>accumulated: <strong>${{r.accumulated_work_ms ?? r.total_duration_ms}} ms</strong><br><small>overlap: ${{esc(r.overlap_ms ?? "UNKNOWN")}} ms</small></td>
            <td>
              <small>unit: ${{esc(r.counts_unit || "UNKNOWN")}}</small><br>
              <span class="badge badge-pass">PASSED: ${{tc.PASSED ?? 0}}</span>
              <span class="badge badge-fail">FAILED: ${{tc.FAILED ?? 0}}</span>
              <span class="badge badge-not-run">NOT_RUN: ${{tc.NOT_RUN ?? 0}}</span>
            </td>
            <td>CPU: <code>${{esc(cpuLabel)}}</code><br>RSS: <code>${{esc(rssLabel)}}</code></td>
            <td>cores: <code>${{esc(ir.cpu_cores ?? "UNKNOWN")}}</code><br>mem: <code>${{esc(ir.mem_total_kib ?? "UNKNOWN")}} KiB</code><br>gov: <code>${{esc(ir.cpu_governor ?? "UNKNOWN")}}</code></td>
            <td>${{bcHtml}}</td>
          `;
          tbody.appendChild(tr);

          (r.failures || []).forEach(f => {{
            allFailures.push({{ commit: r.commit.short, suite: r.selected_suite, ...f }});
          }});
        }});

        if (!allFailures.length) {{
          failuresBox.innerHTML = "<p>No failures recorded.</p>";
        }} else {{
          const ul = document.createElement("ul");
          allFailures.forEach(f => {{
            const li = document.createElement("li");
            li.innerHTML = `<code>${{esc(f.commit)}}</code> [${{esc(f.stage)}} / ${{esc(f.phase)}}]: ${{esc(f.summary)}}`;
            ul.appendChild(li);
          }});
          failuresBox.appendChild(ul);
        }}
      }}

      function update() {{
        const selected = suiteFilter.value;
        const filtered = selected ? runs.filter(r => r.selected_suite === selected) : runs;
        renderTrend(filtered);
        renderTable(filtered);
      }}

      suiteFilter.addEventListener("change", update);
      update();
    }})();
  </script>
</body>
</html>
"""
    out_html.parent.mkdir(parents=True, exist_ok=True)
    out_html.write_text(html_doc, encoding="utf-8")
    return out_html


class ConfinementError(Exception):
    """A path argument points outside `target/reports`."""


def reports_root(out_dir: str | Path) -> Path:
    """The resolved reports directory, which must itself be `<something>/target/reports`."""
    root = Path(out_dir).resolve()
    if tuple(root.parts[-2:]) != REPORTS_ROOT_PARTS:
        raise ConfinementError(
            f"--out-dir must be a target/reports directory, got {redact_text(str(out_dir))}"
        )
    return root


def confine(path: str | Path, root: Path, label: str) -> Path:
    """Resolve `path` (following symlinks) and require it to live under `root`."""
    resolved = Path(path).resolve()
    if resolved != root and root not in resolved.parents:
        raise ConfinementError(f"{label} must be inside target/reports: {redact_text(str(path))}")
    return resolved


def load_runs_from_dir(runs_dir: Path, root: Path | None = None) -> list[dict[str, Any]]:
    if not runs_dir.is_dir():
        return []
    loaded: list[dict[str, Any]] = []
    for path in sorted(runs_dir.glob("*.json")):
        if root is not None:
            confine(path, root, "run file")
        data = json.loads(path.read_text(encoding="utf-8"))
        loaded.append(sanitize_value(data))
    return loaded


def _write_run(run: dict[str, Any], out_dir: Path, root: Path, render: bool) -> int:
    runs_dir = out_dir / "runs"
    runs_dir.mkdir(parents=True, exist_ok=True)
    errors = validate_run(run)
    if errors:
        print(f"validation errors: {errors}", file=sys.stderr)
        return 1

    # Atomic exclusive publish (HSP-591): two parallel branches recorded
    # in the same second on the same commit must neither overwrite each
    # other nor race to the same suffix, and re-recording identical
    # content reuses the existing identifier instead of duplicating it.
    # Each candidate is written to a unique temp file and published with
    # os.link, which fails atomically when the destination exists.
    base_id = run["run_id"]
    suffix = 1
    while True:
        candidate_id = base_id if suffix == 1 else f"{base_id}-{suffix}"
        candidate = run if suffix == 1 else {**run, "run_id": candidate_id}
        text = json.dumps(candidate, indent=2, ensure_ascii=False) + "\n"
        out_file = runs_dir / f"{candidate_id}.json"
        tmp_file = runs_dir / f".tmp-{candidate_id}-{os.urandom(8).hex()}.json"
        tmp_file.write_text(text, encoding="utf-8")
        try:
            os.link(tmp_file, out_file)
        except FileExistsError:
            tmp_file.unlink(missing_ok=True)
            if out_file.read_text(encoding="utf-8") == text:
                break  # identical re-record: reuse this identifier
            suffix += 1
            continue
        except OSError:
            tmp_file.unlink(missing_ok=True)
            raise
        tmp_file.unlink(missing_ok=True)
        break
    print(f"recorded: {out_file}")

    if render:
        runs = load_runs_from_dir(runs_dir, root)
        html_path = render_html(runs, out_dir / "index.html")
        print(f"rendered: {html_path}")
    return 0


def _print_verdict_diagnostics(verdict: dict[str, Any]) -> None:
    result = verdict.get("result", "NOT_RUN")
    accredited = bool(verdict.get("accredited", False))
    print(f"delivery_verdict: result={result} accredited={str(accredited).lower()}")
    if verdict.get("failed"):
        print(
            "delivery_verdict: failed guarantees: " + ", ".join(verdict["failed"]),
            file=sys.stderr,
        )
    if verdict.get("mandatory_not_run"):
        print(
            "delivery_verdict: mandatory NOT_RUN guarantees refuse accreditation: "
            + ", ".join(verdict["mandatory_not_run"]),
            file=sys.stderr,
        )
    if verdict.get("mandatory_blocked"):
        print(
            "delivery_verdict: mandatory BLOCKED guarantees refuse accreditation: "
            + ", ".join(verdict["mandatory_blocked"]),
            file=sys.stderr,
        )


def cmd_record(args: argparse.Namespace) -> int:
    try:
        root = reports_root(args.out_dir)
        out_dir = root
        stamp_path = confine(args.started_at_file, root, "--started-at-file") if args.started_at_file else None
        phases_file_arg = getattr(args, "phases_file", "")
        phases_path = confine(phases_file_arg, root, "--phases-file") if phases_file_arg else (root / PHASES_LOG_NAME)
        verdict_out_arg = getattr(args, "verdict_out", "")
        verdict_out_path = confine(verdict_out_arg, root, "--verdict-out") if verdict_out_arg else None
        if args.source_type == "test-affected":
            input_path = confine(args.input, root, "--input")
            logs_dir = confine(args.logs_dir, root, "--logs-dir") if args.logs_dir else None
            run = build_run_from_test_affected(input_path, logs_dir=logs_dir, recorded_at=args.recorded_at)
        elif args.source_type == "perf-lab":
            run = build_run_from_perf_lab(confine(args.input, root, "--input"), recorded_at=args.recorded_at)
        else:
            stamp = _read_stamp(stamp_path) if stamp_path else None
            recorded_phases = _read_recorded_phases(phases_path) if phases_path.exists() else []
            run = build_run_from_pipeline_args(args, stamp=stamp, recorded_phases=recorded_phases)
            if stamp_path is not None and stamp is not None:
                # The stamp belongs to this run: finalize it so the next run starts clean.
                stamp_path.unlink(missing_ok=True)
            # The phases file stays as run evidence for the report stage to
            # archive; pipeline-start removes it when the next run starts.
    except ConfinementError as error:
        print(f"refused: {error}", file=sys.stderr)
        return 2

    rc = _write_run(run, out_dir, root, args.render)
    if rc != 0:
        return rc

    verdict = run.get("delivery_verdict")
    if isinstance(verdict, dict):
        if verdict_out_path is not None:
            verdict_out_path.parent.mkdir(parents=True, exist_ok=True)
            verdict_out_path.write_text(
                json.dumps(sanitize_value(verdict), indent=2, ensure_ascii=False) + "\n",
                encoding="utf-8",
            )
            print(f"verdict: {verdict_out_path}")
        enforce = bool(getattr(args, "enforce_verdict", False)) or (
            os.environ.get("HODEI_STRICT_DELIVERY", "").strip() == "1"
        )
        if enforce:
            _print_verdict_diagnostics(verdict)
            return int(verdict.get("exit_code", 0 if verdict.get("accredited") else 1))
    return 0


def cmd_enforce_verdict(args: argparse.Namespace) -> int:
    """Enforce a previously computed unified delivery verdict JSON file."""
    try:
        root = reports_root(args.out_dir)
        input_path = confine(args.input, root, "--input")
    except ConfinementError as error:
        print(f"refused: {error}", file=sys.stderr)
        return 2
    if not input_path.is_file():
        print(f"verdict file not found: {redact_text(str(input_path))}", file=sys.stderr)
        return 1
    try:
        raw = json.loads(input_path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        print(f"invalid verdict JSON: {error}", file=sys.stderr)
        return 1
    verdict = raw.get("delivery_verdict") if isinstance(raw, dict) and "delivery_verdict" in raw else raw
    if not isinstance(verdict, dict) or "result" not in verdict:
        print("missing delivery_verdict object", file=sys.stderr)
        return 1
    _print_verdict_diagnostics(verdict)
    if verdict.get("mandatory_blocked") or verdict.get("result") == "BLOCKED":
        return 1
    return int(verdict.get("exit_code", 0 if verdict.get("accredited") else 1))


def cmd_measure(args: argparse.Namespace) -> int:
    """Execute one pipeline command, record phase wall/CPU/RSS metrics, and apply verdict rules."""
    try:
        root = reports_root(args.out_dir)
        phases_path = (
            confine(args.phases_file, root, "--phases-file")
            if args.phases_file
            else (root / PHASES_LOG_NAME)
        )
    except ConfinementError as error:
        print(f"refused: {error}", file=sys.stderr)
        return 2

    if args.shell:
        command = ["bash", "-c", args.shell]
    else:
        cmd = list(args.cmd or [])
        if cmd and cmd[0] == "--":
            cmd = cmd[1:]
        if not cmd:
            print("measure requires either --shell or a command after --", file=sys.stderr)
            return 2
        command = cmd

    skip_file = Path(args.skip_status_file) if args.skip_status_file else None
    mandatory = not bool(getattr(args, "optional", False))
    strict_delivery = (
        bool(getattr(args, "strict_verdict", False))
        or os.environ.get("HODEI_STRICT_DELIVERY", "").strip() == "1"
        or os.environ.get("HODEI_REQUIRE_IT", "").strip() == "1"
    )
    exit_code, record = measure_command(
        command=command,
        stage=args.stage,
        phase=args.phase,
        skip_status_file=skip_file,
        stream_output=True,
        mandatory=mandatory,
        strict_delivery=strict_delivery,
    )
    _append_recorded_phase(phases_path, record)
    record_status = record.get("status")
    result_code = exit_code
    if strict_delivery and record_status in ("NOT_RUN", "BLOCKED") and mandatory:
        print(
            f"{record_status}: mandatory guarantee '{args.stage}' did not execute and refuses delivery accreditation",
            file=sys.stderr,
        )
        result_code = exit_code if exit_code != 0 else 1
    elif args.allow_not_run_exit and exit_code == 77 and not strict_delivery:
        result_code = 0
    if result_code != 0:
        # This failure stops the pipeline before the report stage: archive
        # the final verdict in this run root now (HSP-495), keeping the
        # original exit code and streamed output untouched.
        _finalize_failed_run(root, phases_path)
    return result_code


def _frontend_not_run(root: Path, reason: str, *, record: bool = True) -> int:
    """Record an unexecuted mandatory gate rather than a false pass."""
    print(f"NOT_RUN: frontend overlay: {reason}", file=sys.stderr)
    if not record:
        return 77
    _, record = measure_command(
        [sys.executable, "-c", "raise SystemExit(77)"],
        stage="frontend:overlay", phase="setup", stream_output=False,
    )
    record["failure_summary"] = reason
    _append_recorded_phase(root / PHASES_LOG_NAME, record)
    # Returning 77 stops the pipeline before the report stage: archive
    # this run's final verdict here too (HSP-495).
    _finalize_failed_run(root, root / PHASES_LOG_NAME)
    return 77


def cmd_frontend_sandbox(args: argparse.Namespace) -> int:
    """Run the frontend gate in an ephemeral overlay, or record NOT_RUN.

    Bubblewrap is a gate capability, not a requirement of the standalone
    build. The report directory is pinned by descriptor; no host frontend
    state is removed, and the kernel releases the overlay with the sandbox.
    """
    try:
        reports = reports_root(args.out_dir)
    except ConfinementError as error:
        print(f"refused: {error}", file=sys.stderr)
        return 2
    reports.mkdir(parents=True, exist_ok=True)
    def not_run(reason: str) -> int:
        return _frontend_not_run(reports, reason, record=args.gate == "all")

    frontend = Path.cwd().resolve() / "frontend"
    bwrap = shutil.which("bwrap")
    if not bwrap or not frontend.is_dir():
        return not_run("bwrap or the frontend directory is unavailable")
    try:
        report_fd = os.open(reports, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except OSError as error:
        return not_run(f"cannot pin the report directory: {error}")
    try:
        common = [
            bwrap, "--ro-bind", "/", "/", "--overlay-src", str(frontend),
            "--tmp-overlay", str(frontend), "--bind-fd", str(report_fd), str(reports),
            "--unshare-pid", "--die-with-parent", "--dev", "/dev", "--proc", "/proc",
        ]
        probe = subprocess.run(common + ["--", "/bin/true"], pass_fds=(report_fd,),
                               capture_output=True, text=True, check=False)
        if probe.returncode != 0:
            return not_run(f"bwrap tmp-overlay/bind-fd setup failed: {probe.stderr.strip()}")
        inner = r'''set -euo pipefail
mkdir -p "$HOME" "$TMPDIR" "$PLAYWRIGHT_BROWSERS_PATH"
cd "$4"
"$1" "$2" measure --out-dir "$3" --stage frontend:npm-ci --phase setup -- npm ci --ignore-scripts
"$1" "$2" measure --out-dir "$3" --stage frontend:unit --phase execution -- npm test
"$1" "$2" measure --out-dir "$3" --stage frontend:type-check --phase compile -- npm run type-check
npx playwright install chromium
"$1" "$2" measure --out-dir "$3" --stage frontend:playwright --phase execution -- npx playwright test
'''
        if args.gate != "all":
            # Selective mode keeps the planner's one-gate semantics and
            # lets the caller record the phase once, rather than nesting
            # measurement wrappers or reinstalling shared dependencies.
            inner = r'''set -euo pipefail
mkdir -p "$HOME" "$TMPDIR" "$PLAYWRIGHT_BROWSERS_PATH"
cd "$4"
if [ "$5" = unit ]; then npm test; else npm run type-check; fi
'''
        status_name = f"frontend-bwrap-{os.urandom(16).hex()}.jsonl"
        try:
            status_fd = os.open(status_name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                                0o600, dir_fd=report_fd)
        except OSError as error:
            return not_run(f"cannot reserve bwrap status: {error}")
        try:
            sandbox = common + [
                "--setenv", "HOME", str(frontend / ".hodei-home"),
                "--setenv", "TMPDIR", str(frontend / ".hodei-tmp"),
                "--setenv", "npm_config_cache", str(frontend / ".hodei-npm-cache"),
                "--setenv", "PLAYWRIGHT_BROWSERS_PATH", str(frontend / ".hodei-browsers"),
                "--json-status-fd", str(status_fd), "--", "/bin/bash", "-c", inner,
                "frontend-sandbox", sys.executable, str(Path(__file__).resolve()), str(reports), str(frontend), args.gate,
            ]
            result = subprocess.run(sandbox, pass_fds=(report_fd, status_fd), check=False)
        finally:
            os.close(status_fd)
        try:
            read_fd = os.open(status_name, os.O_RDONLY | os.O_NOFOLLOW, dir_fd=report_fd)
            with os.fdopen(read_fd, encoding="utf-8") as handle:
                statuses = [json.loads(line) for line in handle]
        except (OSError, ValueError):
            statuses = []
        children = [status for status in statuses if isinstance(status, dict) and "child-pid" in status]
        outcomes = [status["exit-code"] for status in statuses if isinstance(status, dict) and "exit-code" in status]
        if not children:
            return not_run("bwrap failed before starting the child")
        if len(outcomes) != 1 or outcomes[0] != result.returncode:
            reason = "frontend sandbox child started but has no consistent terminal outcome"
            print(f"FAILED: {reason}", file=sys.stderr)
            if args.gate == "all":
                _, failure = measure_command(
                    [sys.executable, "-c", "raise SystemExit(1)"],
                    stage="frontend:overlay", phase="setup", stream_output=False,
                )
                failure["failure_summary"] = reason
                _append_recorded_phase(reports / PHASES_LOG_NAME, failure)
                _finalize_failed_run(reports, reports / PHASES_LOG_NAME)
            return 1
        return result.returncode
    finally:
        os.close(report_fd)


def cmd_summary(args: argparse.Namespace) -> int:
    """Print phase-level p50/p95 and CPU/RSS metrics across recorded runs as JSON."""
    try:
        root = reports_root(args.out_dir)
        runs_dir = confine(args.runs_dir, root, "--runs-dir") if args.runs_dir else root / "runs"
        runs = load_runs_from_dir(runs_dir, root)
    except ConfinementError as error:
        print(f"refused: {error}", file=sys.stderr)
        return 2
    if args.suite:
        runs = [r for r in runs if r.get("selected_suite") == args.suite]
    enriched = compute_trends(runs)
    payload = {
        "schema": SCHEMA,
        "runs": len(enriched),
        "phase_metrics": summarize_phases(enriched),
        # Read-only duration view: wall vs accumulated work per run, plus
        # the trials excluded from comparable statistics.
        "duration_runs": [
            {
                "run_id": r.get("run_id"),
                "wall_duration_ms": r.get("wall_duration_ms", UNKNOWN),
                "accumulated_work_ms": r.get("accumulated_work_ms", UNKNOWN),
                "overlap_ms": r.get("overlap_ms", UNKNOWN),
                "concurrent_trial": bool(r.get("concurrent_trial", False)),
                "limits_class": _limits_class(r),
                "comparability_key": r.get("comparability_key", UNKNOWN),
                "baseline_comparison": r.get("baseline_comparison"),
            }
            for r in enriched
        ],
        "excluded_trials": {
            "concurrent": sum(1 for r in enriched if _is_concurrent_trial(r)),
            "unknown_limits": sum(1 for r in enriched if _limits_class(r) == UNKNOWN),
        },
    }
    print(json.dumps(sanitize_value(payload), indent=2, ensure_ascii=False))
    return 0


def _finalize_failed_run(root: Path, phases_path: Path) -> None:
    """Archive the phases so far and the final verdict in this run root (HSP-495).

    PipelineK has no post/finally hook: when a stage fails, the report
    stage never runs and the run root would keep its phases without any
    final verdict. The execution owner -- the `measure` wrapper that ran
    the failing command, or the frontend sandbox gate -- therefore
    finalizes here, before returning the original exit code. The
    original (already streamed) error output is untouched, the stamp is
    consumed exactly as `record` consumes it, and the phases file stays
    as evidence for this run root only. This helper never raises and
    never changes the caller's exit code.
    """
    try:
        phases = _read_recorded_phases(phases_path)
        if not phases:
            return
        stamp_path = root / STAMP_NAME
        stamp = _read_stamp(stamp_path) if stamp_path.exists() else None
        args = argparse.Namespace(
            commit=str((stamp or {}).get("sha") or ""),
            branch=str((stamp or {}).get("branch") or ""),
            now_ms=None,
            recorded_at=None,
            stage="pipeline",
            phase="execution",
            suite=str((stamp or {}).get("suite") or "pipeline:full"),
            status="FAILED",
            skip_status_file="",
            duration_ms=0,
            cpu_user_ms=UNKNOWN,
            cpu_sys_ms=UNKNOWN,
            cpu_pct=UNKNOWN,
            max_rss_kib=UNKNOWN,
            limits=str((stamp or {}).get("limits") or UNKNOWN),
            effective_jobs=(stamp or {}).get("effective_jobs", UNKNOWN),
            cache_temperature=str((stamp or {}).get("cache_temperature") or "unknown"),
            configuration=str((stamp or {}).get("configuration") or UNKNOWN),
            concurrent_trial=bool((stamp or {}).get("concurrent_trial", False)),
            passed=None,
            failed=None,
            not_run=None,
            exit_code=None,
            failure_summary=(
                "the pipeline stopped before the report stage; "
                "final verdict archived by the failing execution (HSP-495)"
            ),
        )
        run = build_run_from_pipeline_args(args, stamp=stamp, recorded_phases=phases)
        _write_run(run, root, root, render=False)
        verdict = run.get("delivery_verdict")
        if isinstance(verdict, dict):
            (root / "delivery-verdict.json").write_text(
                json.dumps(sanitize_value(verdict), indent=2, ensure_ascii=False) + "\n",
                encoding="utf-8",
            )
        if stamp_path.exists():
            stamp_path.unlink(missing_ok=True)
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(
            f"warning: could not archive final verdict in {redact_text(str(root))}: {error}",
            file=sys.stderr,
        )


def cmd_pipeline_start(args: argparse.Namespace) -> int:
    """Write the start stamp; a stamp left by a run that never finished is recorded as FAILED."""
    try:
        root = reports_root(args.out_dir)
    except ConfinementError as error:
        print(f"refused: {error}", file=sys.stderr)
        return 2
    root.mkdir(parents=True, exist_ok=True)
    stamp_path = root / STAMP_NAME
    phases_path = root / PHASES_LOG_NAME

    previous = _read_stamp(stamp_path) if stamp_path.exists() else None
    if previous is not None:
        prior_phases = _read_recorded_phases(phases_path) if phases_path.exists() else []
        abandoned = argparse.Namespace(**vars(args))
        abandoned.commit = str(previous.get("sha") or "")
        abandoned.branch = str(previous.get("branch") or "")
        abandoned.status = "FAILED"
        abandoned.stage = "pipeline"
        abandoned.phase = "execution"
        abandoned.suite = str(previous.get("suite") or args.suite or "pipeline:full")
        abandoned.duration_ms = 0
        abandoned.recorded_at = _iso_from_ms(int(previous["started_at_ms"]))
        abandoned.exit_code = None
        abandoned.failure_summary = (
            "the previous pipeline run never reached the report stage: a stage failed or was interrupted; "
            "its duration is not measured"
        )
        abandoned.passed = abandoned.failed = abandoned.not_run = None
        abandoned.limits = str(previous.get("limits") or UNKNOWN)
        abandoned.effective_jobs = previous.get("effective_jobs", UNKNOWN)
        abandoned.cache_temperature = str(previous.get("cache_temperature") or "unknown")
        abandoned.configuration = str(previous.get("configuration") or UNKNOWN)
        abandoned.concurrent_trial = bool(previous.get("concurrent_trial", False))
        if prior_phases:
            prior_phases.append(
                {
                    "name": "execution",
                    "stage": "pipeline",
                    "duration_ms": 0,
                    "duration_measured": False,
                    "counted_in_total": True,
                    "status": "FAILED",
                    "exit_code": None,
                    "failure_summary": abandoned.failure_summary,
                }
            )
            run = build_run_from_pipeline_args(abandoned, stamp=None, recorded_phases=prior_phases)
        else:
            run = build_run_from_pipeline_args(abandoned, stamp=None)
            run["phases"][0]["duration_measured"] = False
        rc = _write_run(run, root, root, render=False)
        if rc != 0:
            return rc

    phases_path.unlink(missing_ok=True)
    git_info = _git_info_from_cwd()
    stamp_path.write_text(
        json.dumps(
            {
                "started_at_ms": _now_ms(args),
                "sha": git_info["sha"],
                "branch": git_info["branch"],
                "suite": args.suite or "pipeline:full",
                "limits": getattr(args, "limits", UNKNOWN) or UNKNOWN,
                "effective_jobs": _normalize_effective_jobs(getattr(args, "effective_jobs", UNKNOWN)),
                "cache_temperature": _normalize_cache_temperature(getattr(args, "cache_temperature", "unknown")),
                "configuration": _normalize_configuration(getattr(args, "configuration", UNKNOWN)),
                "concurrent_trial": bool(getattr(args, "concurrent_trial", False)),
            }
        )
        + "\n",
        encoding="utf-8",
    )
    print(f"started: {stamp_path}")
    return 0


def cmd_render(args: argparse.Namespace) -> int:
    try:
        root = reports_root(args.out_dir)
        runs_dir = confine(args.runs_dir, root, "--runs-dir") if args.runs_dir else root / "runs"
        runs = load_runs_from_dir(runs_dir, root)
    except ConfinementError as error:
        print(f"refused: {error}", file=sys.stderr)
        return 2
    html_path = render_html(runs, root / "index.html")
    print(f"rendered: {html_path} ({len(runs)} runs)")
    return 0


def cmd_validate(args: argparse.Namespace) -> int:
    failed = False
    for path_str in args.files:
        data = json.loads(Path(path_str).read_text(encoding="utf-8"))
        errors = validate_run(data)
        if errors:
            print(f"INVALID {path_str}: {errors}", file=sys.stderr)
            failed = True
        else:
            print(f"VALID {path_str}")
    return 1 if failed else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    rec = subparsers.add_parser("record", help="record a run JSON into target/reports/runs/")
    rec.add_argument("--source-type", choices=("test-affected", "perf-lab", "pipeline"), required=True)
    rec.add_argument("--input", default="", help="path to source JSON report")
    rec.add_argument("--logs-dir", default="", help="optional logs dir for cargo test counts")
    rec.add_argument("--started-at-file", default="", help="start stamp written by pipeline-start")
    rec.add_argument("--phases-file", default="", help="JSONL phase measurements file inside target/reports")
    rec.add_argument("--skip-status-file", default="", help="optional status file whose NOT_RUN marker downgrades PASS to NOT_RUN")
    rec.add_argument("--now-ms", type=int, default=None, help=argparse.SUPPRESS)
    rec.add_argument("--out-dir", default="target/reports", help="reports output directory")
    rec.add_argument("--recorded-at", default=None, help="override ISO-8601 UTC timestamp")
    rec.add_argument("--render", action="store_true", help="also render index.html")
    rec.add_argument("--verdict-out", default="", help="optional path inside target/reports for delivery verdict JSON")
    rec.add_argument("--enforce-verdict", action="store_true", help="exit non-zero when delivery verdict refuses accreditation")
    rec.add_argument("--stage", default="pipeline")
    rec.add_argument("--phase", default="execution", choices=(*VALID_PHASES, "build"))
    rec.add_argument("--status", default="PASSED", help="PASSED, FAILED, NOT_RUN, BLOCKED or auto (stage reached)")
    rec.add_argument("--suite", default="")
    rec.add_argument("--commit", default="")
    rec.add_argument("--branch", default="")
    rec.add_argument("--duration-ms", type=int, default=0)
    rec.add_argument("--passed", type=int, default=None)
    rec.add_argument("--failed", type=int, default=None)
    rec.add_argument("--not-run", type=int, default=None)
    rec.add_argument("--cpu-user-ms", default=UNKNOWN)
    rec.add_argument("--cpu-sys-ms", default=UNKNOWN)
    rec.add_argument("--cpu-pct", default=UNKNOWN)
    rec.add_argument("--max-rss-kib", default=UNKNOWN)
    rec.add_argument("--limits", default=UNKNOWN)
    rec.add_argument("--effective-jobs", default=UNKNOWN, help="effective parallelism (jobs/branches); UNKNOWN when not declared")
    rec.add_argument("--cache-temperature", default="unknown", choices=("cold", "warm", "unknown", UNKNOWN))
    rec.add_argument("--configuration", default=UNKNOWN, help="configuration fingerprint for comparability")
    rec.add_argument("--concurrent-trial", action="store_true", help="mark timing as contaminated by a concurrent trial")
    rec.add_argument("--exit-code", type=int, default=None)
    rec.add_argument("--failure-summary", default="")
    rec.set_defaults(handler=cmd_record)

    ren = subparsers.add_parser("render", help="render static offline HTML trend report")
    ren.add_argument("--out-dir", default="target/reports")
    ren.add_argument("--runs-dir", default="")
    ren.set_defaults(handler=cmd_render)

    start = subparsers.add_parser("pipeline-start", help="stamp the start of a pipeline run")
    start.add_argument("--out-dir", default="target/reports")
    start.add_argument("--suite", default="pipeline:full")
    start.add_argument("--limits", default=UNKNOWN)
    start.add_argument("--effective-jobs", default=UNKNOWN)
    start.add_argument("--cache-temperature", default="unknown", choices=("cold", "warm", "unknown", UNKNOWN))
    start.add_argument("--configuration", default=UNKNOWN)
    start.add_argument("--concurrent-trial", action="store_true")
    start.add_argument("--now-ms", type=int, default=None, help=argparse.SUPPRESS)
    for name, kw in (("--cpu-user-ms", UNKNOWN), ("--cpu-sys-ms", UNKNOWN), ("--cpu-pct", UNKNOWN), ("--max-rss-kib", UNKNOWN)):
        start.add_argument(name, default=kw, help=argparse.SUPPRESS)
    start.add_argument("--recorded-at", default=None, help=argparse.SUPPRESS)
    start.add_argument("--render", action="store_true", help=argparse.SUPPRESS)
    start.set_defaults(handler=cmd_pipeline_start)

    val = subparsers.add_parser("validate", help="validate run JSON files")
    val.add_argument("files", nargs="+")
    val.set_defaults(handler=cmd_validate)

    meas = subparsers.add_parser("measure", help="run a command and record wall/CPU/RSS phase metrics")
    meas.add_argument("--out-dir", default="target/reports")
    meas.add_argument("--phases-file", default="")
    meas.add_argument("--stage", required=True)
    meas.add_argument("--phase", required=True, choices=(*VALID_PHASES, "build"))
    meas.add_argument("--skip-status-file", default="")
    meas.add_argument("--optional", action="store_true", help="mark this guarantee optional so NOT_RUN does not block delivery")
    meas.add_argument("--strict-verdict", action="store_true", help="exit non-zero when a mandatory guarantee resolves to NOT_RUN or BLOCKED")
    meas.add_argument("--allow-not-run-exit", action="store_true", help="exit 0 when child exits 77 (still recorded as NOT_RUN or BLOCKED)")
    meas.add_argument("--shell", default="", help="shell command string executed via bash -c")
    meas.add_argument("cmd", nargs=argparse.REMAINDER)
    meas.set_defaults(handler=cmd_measure)

    frontend = subparsers.add_parser("frontend-sandbox", help="run frontend gates in an ephemeral overlay")
    frontend.add_argument("--out-dir", required=True)
    frontend.add_argument("--gate", choices=("all", "unit", "type-check"), default="all")
    frontend.set_defaults(handler=cmd_frontend_sandbox)

    enf = subparsers.add_parser("enforce-verdict", help="exit non-zero when a recorded delivery verdict refuses accreditation")
    enf.add_argument("--out-dir", default="target/reports")
    enf.add_argument("--input", required=True, help="path inside target/reports to verdict or run JSON")
    enf.set_defaults(handler=cmd_enforce_verdict)

    summ = subparsers.add_parser("summary", help="print per-phase p50/p95 and CPU/RSS JSON summary")
    summ.add_argument("--out-dir", default="target/reports")
    summ.add_argument("--runs-dir", default="")
    summ.add_argument("--suite", default="")
    summ.set_defaults(handler=cmd_summary)

    args = parser.parse_args()
    return args.handler(args)


if __name__ == "__main__":
    raise SystemExit(main())
