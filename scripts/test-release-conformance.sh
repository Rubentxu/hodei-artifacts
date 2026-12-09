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
# ways the contract is broken. The receipts directory of the tree is saved
# and restored around the run (a kill without unwind — SIGKILL, OOM — skips
# the restore and leaves the synthetic receipts behind; delete
# `target/uat/hsp111-npm-receipts/` in that case: the next real suite run
# recreates the receipts).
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
WORK="$(mktemp -d)"
restore_receipts() {
  if [ -d "$WORK/receipts.saved" ]; then
    rm -rf "$RECEIPTS_DIR"
    mv "$WORK/receipts.saved" "$RECEIPTS_DIR"
  else
    rm -rf "$RECEIPTS_DIR"
  fi
  rm -rf "$WORK"
}
trap restore_receipts EXIT

echo "== suite of the conformance report of the release cycle"
echo "   tree: $COMMIT"

# --- The poisoned receipts of this run ---------------------------------------
#
# saved: whatever the tree had recorded (the suite restores it at the end).
# good.json: an honest receipt of THIS build (the report keeps it).
# poisoned.json: an envelope of THIS build carrying an observation of
#   ANOTHER build — the case the filter of the producer has to refuse,
#   because the verifier kills any bundle that carries it.
mkdir -p "$RECEIPTS_DIR"
if compgen -G "$RECEIPTS_DIR/*.json" > /dev/null; then
  mv "$RECEIPTS_DIR" "$WORK/receipts.saved"
  mkdir -p "$RECEIPTS_DIR"
fi
cat > "$RECEIPTS_DIR/zz-good.json" <<EOF
{
  "commit": "$COMMIT",
  "observations": [
    {
      "suite": "hsp111_npm_cli",
      "case": "good_case_of_this_build",
      "outcome": "pass",
      "commit": "$COMMIT",
      "client_version": "npm 11.12.1",
      "route": "/npm/npm-all/left-pad"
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
  if grep -q "good_case_of_this_build" "$REPORT"; then
    ok "the report carries the honest observation of this build"
  else
    bad "the report lost the honest observation of this build:
$(sed 's/^/    /' "$REPORT")"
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
