#!/usr/bin/env bash
# Validate the served derivative without retiring the separate modular reference.
set -euo pipefail
export REDOCLY_TELEMETRY=off

ROOT="$(git rev-parse --show-toplevel)"
SRC="$ROOT/docs/openapi/openapi.yaml"
BUNDLED="$ROOT/docs/openapi/bundled.yaml"
SERVED="$ROOT/docs/openapi/served.json"
REDOCLY_VERSION="2.90.0"
# Every invocation owns its evidence, including callers with a shared UAT root.
EVIDENCE_ROOT="${UAT_ROOT:-${HODEI_UAT_ROOT:-$ROOT/target}/openapi}"
mkdir -p "$EVIDENCE_ROOT"
RUN_DIR="$(mktemp -d "$EVIDENCE_ROOT/run.XXXXXXXXXXXX")"
OUT="$RUN_DIR/bundled.generated.yaml"
printf '%s\n' "$RUN_DIR"

# Use an existing installation only. Never let npx fetch a floating release.
CLI="${REDOCLY_CLI:-}"
if [ -z "$CLI" ]; then
    for candidate in "$ROOT/node_modules/@redocly/cli/bin/cli.js" \
        "${npm_config_cache:-$HOME/.npm}"/_npx/*/node_modules/@redocly/cli/bin/cli.js; do
        if [ -f "$candidate" ] && [ "$(node "$candidate" --version 2>/dev/null)" = "$REDOCLY_VERSION" ]; then
            CLI="$candidate"
            break
        fi
    done
fi
if [ ! -f "$CLI" ] || [ "$(node "$CLI" --version 2> "$RUN_DIR/tool-version.log")" != "$REDOCLY_VERSION" ]; then
    printf 'NOT_RUN: an existing Redocly CLI %s installation is required (REDOCLY_CLI)\n' "$REDOCLY_VERSION" >&2
    exit 77
fi
printf '%s\n' "$REDOCLY_VERSION" > "$RUN_DIR/tool-version.txt"
sha256sum "$CLI" > "$RUN_DIR/tool.sha256"

lint_document() {
    local document="$1" log="$2"
    shift 2
    if ! node "$CLI" lint "$document" --format=json "$@" > "$log" 2> "$log.stderr"; then
        printf 'OpenAPI validation failed: %s\n' "$log" >&2
        return 1
    fi
    # Keep Redocly severities: warnings are reported, never hidden or called
    # zero. Errors or incomplete machine output cannot yield validation.
    python3 -I - "$log" <<'PY'
import json, sys
with open(sys.argv[1]) as source:
    report = json.load(source)
totals = report['totals']
assert set(totals) == {'errors', 'warnings', 'ignored'}, totals
assert all(type(count) is int and count >= 0 for count in totals.values()), totals
problems = report['problems']
assert isinstance(problems, list), problems
assert totals['errors'] == 0, totals
assert not any(problem['severity'] == 'error' for problem in problems), problems
warnings = [problem for problem in problems if problem['severity'] == 'warn']
assert len(warnings) == totals['warnings'], totals
print(f"Redocly: {totals['errors']} errors, {totals['warnings']} warnings, {totals['ignored']} ignored ({sys.argv[1]})")
for warning in warnings:
    print(f"WARNING {warning['ruleId']}: {warning['message']}; {json.dumps(warning['location'])}")
PY
}

# Preserve the legacy YAML consumer and its existing synchronization guarantee.
lint_document "$SRC" "$RUN_DIR/lint.log" || exit 1
if ! node "$CLI" bundle "$SRC" -o "$OUT" > "$RUN_DIR/bundle.log" 2>&1; then
    printf 'OpenAPI reference bundle failed: %s\n' "$RUN_DIR/bundle.log" >&2
    exit 2
fi
if ! cmp -s "$BUNDLED" "$OUT"; then
    printf 'The modular reference bundle drifted; regenerate with Redocly %s\n' "$REDOCLY_VERSION" >&2
    exit 3
fi

# This gate checks schema, references and operation identity, not hypothetical
# completeness or authentication changes to the partial existing catalog.
printf '%s\n' 'extends: [spec]' 'rules:' \
    '  no-unresolved-refs: error' \
    '  operation-operationId: error' \
    '  operation-operationId-unique: error' > "$RUN_DIR/served-lint.yaml"
lint_document "$SERVED" "$RUN_DIR/served-lint.log" --config "$RUN_DIR/served-lint.yaml" || exit 1

# These commands inherit the caller target/profile. No shared target is reset,
# and each export goes to its own evidence directory before byte comparison.
cd "$ROOT"
cargo run --locked --offline --quiet --example export_openapi \
    > "$RUN_DIR/served.generated.json" 2> "$RUN_DIR/export.log"
if ! cmp -s "$SERVED" "$RUN_DIR/served.generated.json"; then
    printf 'The served derivative drifted: regenerate with the export_openapi example\n' >&2
    exit 3
fi
cargo test --locked --offline --lib openapi::tests -- --nocapture > "$RUN_DIR/catalog-tests.log" 2>&1
cargo test --locked --offline --lib router::openapi_tests -- --nocapture > "$RUN_DIR/http-tests.log" 2>&1
for log in "$RUN_DIR/catalog-tests.log" "$RUN_DIR/http-tests.log"; do
    if ! grep -Eq 'test result: ok\. [1-9][0-9]* passed;' "$log"; then
        printf 'No passing contract tests were recorded: %s\n' "$log" >&2
        exit 1
    fi
done
sha256sum "$SERVED" "$RUN_DIR/served.generated.json" > "$RUN_DIR/served.sha256"
printf 'The partial served contract is validated, exported, embedded and served byte-identically; the separate YAML reference bundle remains in sync\n'
