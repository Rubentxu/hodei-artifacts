#!/usr/bin/env bash
# Suite of the conformance report of the release cycle (HSP-396, P2 of the
# goldfish review): the receipts the tree records are merged into ONE report
# at the root of the bundle by scripts/package-oci.sh, and the bundle has to
# survive its own scripts/verify-release.sh — including the poisoned case: a
# receipt whose envelope names THIS build while one of its observations
# belongs to ANOTHER build must not ride into the report. The verifier
# refuses an observation of another build, so a producer that let one
# through would produce a bundle its own verifier kills.
#
# The suite drives the REAL packager end to end (binary, tarball, OCI image,
# SBOMs, provenance, signing), so it costs minutes, not seconds: it is the
# gate of a release blocker. Run it before packaging a release or touching
# the merge, from a COMMITTED tree (the packager refuses a dirty one). It
# reports EVERY failing check before exiting 1, so a red run says all the
# ways the contract is broken. The receipts directories of the tree are
# saved and restored around the run (a kill without unwind — SIGKILL,
# OOM — skips the restore and leaves the synthetic receipts behind;
# delete `target/uat/hsp111-npm-receipts/` and
# `target/uat/hsp112-pypi-receipts/` in that case: the next real suite
# run recreates the receipts). HSP-593: the fixtures speak of declared
# cases and the suite renders the declared-cases manifest with the
# hsp142 selection test before packaging, as a release tree must.
#
# Usage: scripts/test-release-conformance.sh

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERIFY="$ROOT/scripts/verify-release.sh"

PASS=0
FAILURES=0
bad() { FAILURES=$((FAILURES + 1)); echo "FAIL: $*" >&2; }
ok() { PASS=$((PASS + 1)); echo "ok - $*"; }
# Preflight only: without the packager there is nothing to check.
fail() { echo "FAIL: $*" >&2; exit 1; }

COMMIT="$(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)"
TARGET_DIR="$(cd "$ROOT" && CARGO_TARGET_DIR="$PWD/target" cargo metadata --no-deps --format-version 1 \
  | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p' | head -n 1)"
RECEIPTS_DIR="$TARGET_DIR/uat/hsp111-npm-receipts"
PIP_RECEIPTS_DIR="$TARGET_DIR/uat/hsp112-pypi-receipts"
WORK="$(mktemp -d)"
restore_receipts() {
  if [ -d "$WORK/receipts.saved" ]; then
    rm -rf "$RECEIPTS_DIR"
    mv "$WORK/receipts.saved" "$RECEIPTS_DIR"
  else
    rm -rf "$RECEIPTS_DIR"
  fi
  if [ -d "$WORK/pip-receipts.saved" ]; then
    rm -rf "$PIP_RECEIPTS_DIR"
    mv "$WORK/pip-receipts.saved" "$PIP_RECEIPTS_DIR"
  else
    rm -rf "$PIP_RECEIPTS_DIR"
  fi
  rm -rf "$WORK"
}
trap restore_receipts EXIT

echo "== suite of the conformance report of the release cycle"
echo "   tree: $COMMIT"

# --- The declared-cases manifest of this run ---------------------------------
#
# HSP-593 AC3: the packager attributes receipts against the manifest
# the matrix test renders from the Rust registry. Run the selection
# test that writes it, against the same target directory the packager
# reads, so the fixtures below speak of cases the registry declares.
echo "==> rendering the declared-cases manifest (hsp142 selection test)"
(cd "$ROOT" && CARGO_TARGET_DIR="$TARGET_DIR" cargo test --test hsp142_capability_matrix \
  the_matrix_selects_the_suites_that_accredit_each_cell > "$WORK/hsp142.log" 2>&1) \
  || fail "the hsp142 selection test failed: $(tail -5 "$WORK/hsp142.log")"
[ -f "$TARGET_DIR/uat/hsp142-declared-cases.json" ] \
  || fail "the selection test wrote no declared-cases manifest"

# --- The poisoned receipts of this run ---------------------------------------
#
# saved: whatever the tree had recorded (the suite restores it at the end).
# good.json: an honest receipt of THIS build for a declared native
#   case (the report keeps it).
# poisoned.json: an envelope of THIS build carrying an observation of
#   ANOTHER build — the case the filter of the producer has to refuse,
#   because the verifier kills any bundle that carries it.
# zz-pip.json (in hsp112-pypi-receipts): a declared native pip case in
#   ANOTHER suite's receipts directory — the packager scans every
#   *-receipts directory since HSP-593, so it is no longer invisible.
# zz-foreign.json: a declared native cargo case stamped with another
#   client's version — a foreign receipt the merge must exclude.
mkdir -p "$RECEIPTS_DIR"
if compgen -G "$RECEIPTS_DIR/*.json" > /dev/null; then
  mv "$RECEIPTS_DIR" "$WORK/receipts.saved"
  mkdir -p "$RECEIPTS_DIR"
fi
mkdir -p "$PIP_RECEIPTS_DIR"
if compgen -G "$PIP_RECEIPTS_DIR/*.json" > /dev/null; then
  mv "$PIP_RECEIPTS_DIR" "$WORK/pip-receipts.saved"
  mkdir -p "$PIP_RECEIPTS_DIR"
fi
cat > "$RECEIPTS_DIR/zz-good.json" <<EOF
{
  "commit": "$COMMIT",
  "observations": [
    {
      "suite": "hsp111_npm_cli",
      "case": "npm_installs_through_a_group_and_again_offline_from_the_cache",
      "outcome": "pass",
      "commit": "$COMMIT",
      "client_version": "npm 11.12.1",
      "route": "/npm/npm-all/left-pad"
    }
  ]
}
EOF
cat > "$PIP_RECEIPTS_DIR/zz-pip.json" <<EOF
{
  "commit": "$COMMIT",
  "observations": [
    {
      "suite": "hsp112_pypi_e2e",
      "case": "pip_downloads_a_wheel_through_the_proxy_and_its_cache_serves_when_the_upstream_dies",
      "outcome": "pass",
      "commit": "$COMMIT",
      "client_version": "pip 24.0",
      "route": "/pypi/pypi-proxy/labpkg"
    }
  ]
}
EOF
cat > "$RECEIPTS_DIR/zz-foreign.json" <<EOF
{
  "commit": "$COMMIT",
  "observations": [
    {
      "suite": "hsp119_cargo_cli",
      "case": "cargo_publishes_adds_and_builds_against_the_registry",
      "outcome": "pass",
      "commit": "$COMMIT",
      "client_version": "pnpm 9.1.0",
      "route": "/cargo/cargo-hosted/reg"
    }
  ]
}
EOF
cat > "$RECEIPTS_DIR/zz-poisoned.json" <<EOF
{
  "commit": "$COMMIT",
  "observations": [
    {
      "suite": "hsp111_npm_cli",
      "case": "poisoned_case_of_another_build",
      "outcome": "pass",
      "commit": "another-build-aaaa",
      "client_version": "npm 11.12.1",
      "route": "/npm/npm-all/left-pad"
    }
  ]
}
EOF

# --- The real packager over the poisoned receipts -----------------------------
echo "==> packaging (the real scripts/package-oci.sh, minutes, not seconds)"
CARGO_TARGET_DIR="$TARGET_DIR" "$ROOT/scripts/package-oci.sh" "$WORK/dist" > "$WORK/package.log" 2>&1 \
  || fail "the packager failed: $(tail -5 "$WORK/package.log")"
ok "the packager produced the bundle (exit 0)"

ARCH="$(uname -m)"
# The report is named after the version the packager read, not after a
# constant written here: a hardcoded version made this suite look for a file
# that the next release does not name, and the check would report a missing
# conformance report that nobody had lost.
VERSION="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$ROOT/Cargo.toml" | head -n 1)"
REPORT="$WORK/dist/hodei-artifacts-api-${VERSION}-${ARCH}.conformance.json"
if [ ! -f "$REPORT" ]; then
  bad "the bundle carries no conformance report at the root: $REPORT is missing"
else
  ok "the bundle carries the report at the root"

  # The poisoned observation must not be in the report; the honest one must.
  if grep -q "poisoned_case_of_another_build" "$REPORT"; then
    bad "the report carries the observation of another build:
$(grep -B2 -A4 poisoned_case_of_another_build "$REPORT" | sed 's/^/    /')"
  else
    ok "the report carries no observation of another build"
  fi
  if grep -q "npm_installs_through_a_group_and_again_offline_from_the_cache" "$REPORT"; then
    ok "the report carries the honest observation of this build"
  else
    bad "the report lost the honest observation of this build:
$(sed 's/^/    /' "$REPORT")"
  fi
  # HSP-593: the pip receipt lived in another suite's directory and
  # the foreign cargo receipt named another client. The first must
  # travel (no longer invisible); the second must not (a receipt of
  # another client never shows as this case's own).
  if grep -q "pip_downloads_a_wheel_through_the_proxy_and_its_cache_serves_when_the_upstream_dies" "$REPORT"; then
    ok "the report carries the pip observation from the other receipts directory"
  else
    bad "the report lost the pip observation of the other receipts directory:
$(sed 's/^/    /' "$REPORT")"
  fi
  if grep -q "cargo_publishes_adds_and_builds_against_the_registry" "$REPORT"; then
    bad "the report carries the foreign-client observation as its own:
$(grep -B2 -A4 cargo_publishes_adds_and_builds_against_the_registry "$REPORT" | sed 's/^/    /')"
  else
    ok "the report carries no observation of another client"
  fi
fi

# --- The bundle must survive its own verifier ---------------------------------
if "$VERIFY" "$WORK/dist" > "$WORK/verify.log" 2>&1; then
  ok "the bundle survives its own verifier"
  grep -E "^(conformance|OK):" "$WORK/verify.log" | sed 's/^/   /'
else
  STATUS=$?
  bad "the bundle is REJECTED by its own verifier (exit $STATUS) — the producer
      emitted a bundle the release cannot verify:
$(grep -Ev "gpgv|La suma" "$WORK/verify.log" | sed 's/^/   /')"
fi

if [ "$FAILURES" -gt 0 ]; then
  echo "suite RED: $FAILURES check(s) failed, $PASS passed" >&2
  exit 1
fi
echo "suite ok: $PASS check(s) passed"
