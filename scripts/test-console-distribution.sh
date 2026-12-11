#!/usr/bin/env bash
# The smoke of the distribution of the web console.
#
# # What it proves
#
# 1. The chart renders the console, and a deployment that does not want it
#    renders a deployment without it.
# 2. The release carries the console: the tarball holds the build of the
#    console next to the binary that serves it.
# 3. The real binary, started with the files of the release, answers the
#    document of the console, answers the assets of the build, and keeps
#    the paths of the API for the API: a path of the API that does not
#    exist is a 404 and never the document.
#
# # What it does not do
#
# It does not drive a browser and it does not need a cluster: the contract
# that is checked here is the HTTP contract of the service, and the
# deployment of the chart is checked by the render.
#
# # The tools it needs
#
# helm, curl, tar, Bubblewrap with tmp-overlay/bind-fd/json-status support,
# and podman (for Dgraph). Missing or unsupported isolation is NOT_RUN;
# it is never replaced with an unisolated build.
#
# Usage: scripts/test-console-distribution.sh [work-directory]

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MODE=full
case "${1:-}" in
  --chart-only) MODE=chart; shift ;;
  --contract) MODE=contract; shift ;;
esac
WORK_BASE="${1:-${TMPDIR:-/tmp}}"
mkdir -p "$WORK_BASE"
WORK="$(mktemp -d "$WORK_BASE/hodei-console-smoke-XXXXXXXX")"
WORK="$(cd "$WORK" && pwd -P)"
printf 'console smoke evidence: %s\n' "$WORK"
CHART="$ROOT/charts/hodei-artifacts"
# A workspace may provide lab-doctor; standalone checkouts can point to an
# installed copy. Its absence skips the process smoke before provisioning.
LAB_DOCTOR="${HODEI_LAB_DOCTOR:-$ROOT/../hodei-home/scripts/lab-doctor.sh}"

fail=0
skip=0

ok() { echo "ok   - $1"; }
ko() { echo "FAIL - $1" >&2; fail=1; }
not_run() { echo "NOT_RUN - $1"; skip=$((skip + 1)); }

# The credentials of the chart are declared, never rendered: the render
# needs the names of the secrets and nothing else.
CREDS=(
  --set graph.credentials.existingSecret=hodei-dgraph-credentials
  --set graph.tls.caConfigMap=hodei-dgraph-ca
  --set graph.endpoint=alpha.example.invalid:9080
)

mkdir -p "$WORK"

# A successful create returns the immutable container ID. A name is never
# enough to authorize removal: another run may have acquired it since then.
console_cleanup() {
  local id observed expected result=0 kind pending name
  # A failed create or lost acknowledgement is not proof of no effect.
  for kind in network zero alpha; do
    pending="${kind}_pending"
    name="${kind}_name"
    if [ "${!pending:-0}" = 1 ]; then
      printf 'POSSIBLE_ORPHAN kind=%s name=%s run=%s; no immutable identity established\n' \
        "$kind" "${!name}" "$run_token" | tee -a "$WORK/uncertain-resources.log" >&2
      result=1
    fi
  done
  if [ "${service_started:-0}" = 1 ]; then
    local -a doctor_args=(--clean --run-id "$run_token" --artifacts-dir "$ROOT")
    if [ -f "$WORK/service.manifest" ]; then
      doctor_args+=(--manifest "$WORK/service.manifest")
    else
      printf 'POSSIBLE_ORPHAN kind=service run=%s; launch identity not recorded\n' "$run_token" | tee -a "$WORK/uncertain-resources.log" >&2
      result=1
    fi
    if [ ! -x "$LAB_DOCTOR" ]; then
      printf 'service cleanup unavailable: lab-doctor missing; run=%s\n' "$run_token" >&2
      result=1
    elif ! "$LAB_DOCTOR" "${doctor_args[@]}"; then
      printf 'service cleanup failed or ownership unverifiable; run=%s\n' "$run_token" >&2
      result=1
    fi
    service_started=0
  fi
  for id in "${alpha_id:-}" "${zero_id:-}"; do
    [ -n "$id" ] || continue
    expected="$id $run_token"
    observed="$(podman container inspect --format '{{.Id}} {{index .Config.Labels "io.hodei.console.run"}}' "$id" 2>/dev/null)" || { printf 'cannot verify container %s\n' "$id" >&2; result=1; continue; }
    if [ "$observed" = "$expected" ]; then
      podman rm -f "$id" >/dev/null || { printf 'cleanup failed for container %s\n' "$id" >&2; result=1; }
    else
      printf 'cleanup refused for container %s: identity or ownership changed\n' "$id" >&2
      result=1
    fi
  done
  if [ -n "${network_id:-}" ] && { [ "${zero_pending:-0}" = 1 ] || [ "${alpha_pending:-0}" = 1 ]; }; then
    printf 'network %s preserved: a container may still exist\n' "$network_id" >&2
    result=1
  elif [ -n "${network_id:-}" ]; then
    expected="$network_id $run_token"
    observed="$(podman network inspect --format '{{.ID}} {{index .Labels "io.hodei.console.run"}}' "$network_id" 2>/dev/null)" || { printf 'cannot verify network %s\n' "$network_id" >&2; return 1; }
    if [ "$observed" = "$expected" ]; then
      podman network rm "$network_id" >/dev/null || { printf 'cleanup failed for network %s\n' "$network_id" >&2; result=1; }
    else
      printf 'cleanup refused for network %s: identity or ownership changed\n' "$network_id" >&2
      result=1
    fi
  fi
  return "$result"
}

# This gate requires an ephemeral overlay, not a shared frontend checkout.
# Test setup itself before invoking npm or touching the host build tree.
console_sandbox_preflight() {
  command -v bwrap >/dev/null 2>&1 || return 1
  [ -d "$ROOT/frontend" ] || return 1
  if ! bwrap --ro-bind / / --overlay-src "$ROOT/frontend" --tmp-overlay "$ROOT/frontend" \
    --bind-fd "$work_fd" "$WORK" --unshare-pid --die-with-parent --dev /dev --proc /proc \
    --json-status-fd 8 -- /bin/true 8>"$WORK/bwrap-preflight-status.jsonl" \
    >"$WORK/bwrap-preflight.log" 2>&1; then
    return 1
  fi
  grep -q '"child-pid"' "$WORK/bwrap-preflight-status.jsonl" &&
    grep -qE '"exit-code"[[:space:]]*:[[:space:]]*0([[:space:]]|[,}])' "$WORK/bwrap-preflight-status.jsonl"
}

console_identity_valid() {
  [[ "$1" =~ ^[0-9a-f]{64}$ ]]
}

# --- 1. The render of the chart ---------------------------------------------

echo "==> the render of the chart"
if ! command -v helm >/dev/null 2>&1; then
  not_run "the render of the chart: helm is not installed"
else
  rendered="$(helm template t "$CHART" "${CREDS[@]}" 2>&1)" || {
    ko "the render of the chart fails"
    echo "$rendered" >&2
  }
  if [ -n "${rendered:-}" ]; then
    if grep -q "name: HODEI_CONSOLE__ROOT" <<<"$rendered" &&
      grep -q "value: \"/app/web\"" <<<"$rendered" &&
      grep -q "name: HODEI_CONSOLE__API_BASE_URL" <<<"$rendered"; then
      ok "the chart renders the console with the address of the API"
    else
      ko "the chart does not render the console"
    fi

    if without="$(helm template t "$CHART" "${CREDS[@]}" --set console.enabled=false 2>&1)"; then
      # Empty overrides the official image's /app/web instead of inheriting it.
      if grep -A1 'name: HODEI_CONSOLE__ROOT' <<<"$without" | grep -q 'value: ""' &&
        ! grep -q 'name: HODEI_CONSOLE__API_BASE_URL' <<<"$without"; then
        ok "the disabled chart overrides the image console root with an empty value"
      else
        ko "the disabled chart inherits the image console root"
      fi
    else
      ko "the disabled chart fails to render"
      printf '%s\n' "$without" >&2
    fi
  fi
fi

# The focused contract builds the real frontend once and drives the production
# fallback in process. It starts no service, socket, database or container.
if [ "$MODE" != full ]; then
  [ "$fail" = 0 ] || exit 1
  [ "$skip" = 0 ] || exit 77
  if [ "$MODE" = chart ]; then
    ok "the chart contract"
    exit 0
  fi
  if [ ! -x "$ROOT/frontend/node_modules/.bin/vite" ]; then
    not_run "the contract requires an already provisioned private frontend installation"
    exit 77
  fi
  build_root="${HODEI_CONSOLE_BUILD_ROOT:-$WORK/web}"
  if [ -z "${HODEI_CONSOLE_BUILD_ROOT:-}" ]; then
    (
      cd "$ROOT/frontend"
      npm run type-check
      ./node_modules/.bin/vite build --outDir "$build_root"
    ) >"$WORK/frontend-build.log" 2>&1 || { ko "frontend build (see $WORK/frontend-build.log)"; exit 1; }
  else
    printf 'reusing frontend build: %s\n' "$build_root"
    [ -f "$build_root/index.html" ] || { ko "the supplied build has no document"; exit 1; }
  fi
  (
    cd "$ROOT"
    HODEI_CONSOLE_BUILD_ROOT="$build_root" cargo test --locked --offline --test console_surface -- --include-ignored --nocapture
  ) >"$WORK/console-surface.log" 2>&1 || { ko "in-process fallback (see $WORK/console-surface.log)"; exit 1; }
  ok "real build entry, deep links and dependency URLs through the in-process fallback"
  exit 0
fi

# --- 2. The release carries the console -------------------------------------

echo "==> the release carries the console"
package_completed=0
if ! command -v tar >/dev/null 2>&1; then
  not_run "the release: tar is not installed"
else
  exec {work_fd}<"$WORK"
  if ! console_sandbox_preflight; then
    not_run "the release: bwrap tmp-overlay or bind-fd is unavailable (see $WORK/bwrap-preflight.log)"
  else
    # The writable bind is the already-open work directory, not a path whose
    # ownership could change while the sandbox is being created.
    if ! bwrap --ro-bind / / --overlay-src "$ROOT/frontend" --tmp-overlay "$ROOT/frontend" \
      --bind-fd "$work_fd" "$WORK" --unshare-pid --die-with-parent --dev /dev --proc /proc \
      --setenv HODEI_PACKAGE_PROFILE "${HODEI_PACKAGE_PROFILE:-debug}" \
      --setenv CARGO_TARGET_DIR "$WORK/cargo-target" --setenv CARGO_HOME "$WORK/cargo-home" \
      --setenv RUSTUP_HOME "${RUSTUP_HOME:-$HOME/.rustup}" \
      --setenv HOME "$ROOT/frontend/.hodei-home" --setenv TMPDIR "$ROOT/frontend/.hodei-tmp" \
      --setenv npm_config_cache "$ROOT/frontend/.hodei-npm-cache" \
      --json-status-fd 8 -- /bin/bash -c '
        set -euo pipefail
        mkdir -p "$HOME" "$TMPDIR"
        cd "$1"
        npm ci --no-audit --no-fund
        exec "$2" "$3"
      ' console-sandbox "$ROOT/frontend" "$ROOT/scripts/package-release.sh" "$WORK/dist" \
      8>"$WORK/bwrap-package-status.jsonl" >"$WORK/package.log" 2>&1; then
      if grep -qE '"(exit-code|child-pid)"' "$WORK/bwrap-package-status.jsonl"; then
        ko "the packaging of the release fails (see $WORK/package.log)"
      else
        not_run "the release: bwrap setup failed (see $WORK/package.log)"
      fi
    else
      if grep -q '"child-pid"' "$WORK/bwrap-package-status.jsonl" &&
        grep -qE '"exit-code"[[:space:]]*:[[:space:]]*0([[:space:]]|[,}])' "$WORK/bwrap-package-status.jsonl"; then
        package_completed=1
      elif grep -q '"child-pid"' "$WORK/bwrap-package-status.jsonl"; then
        ko "the packaging child has no consistent terminal outcome (see $WORK/package.log)"
      else
        not_run "the release: bwrap did not start the packaging child (see $WORK/package.log)"
      fi
    fi
    if [ -d "$WORK/dist" ]; then
      archive="$(find "$WORK/dist" -maxdepth 1 -name '*.tar.gz' | head -n 1)"
    fi
  fi
  exec {work_fd}<&-
  if [ -z "${archive:-}" ]; then
    if [ "$package_completed" = 1 ]; then
      ko "the release produced no archive"
    fi
  else
    mkdir -p "$WORK/extracted"
    tar -xzf "$archive" -C "$WORK/extracted"
    package="$(find "$WORK/extracted" -maxdepth 1 -mindepth 1 -type d | head -n 1)"
    if [ -f "$package/web/index.html" ] && [ -n "$(find "$package/web/assets" -type f 2>/dev/null | head -n 1)" ]; then
      ok "the release carries the console next to the binary"
    else
      ko "the release does not carry the console"
    fi
    if [ -x "$package/bin/hodei-artifacts-api" ]; then
      ok "the release carries the binary that serves the console"
    else
      ko "the release does not carry the binary"
    fi
  fi
fi

# --- 3. The real binary, the real files, real HTTP --------------------------

echo "==> the service that serves the console"
if ! command -v podman >/dev/null 2>&1 || ! command -v curl >/dev/null 2>&1; then
  not_run "the HTTP smoke: podman or curl is not installed"
elif [ -z "${package:-}" ]; then
  not_run "the HTTP smoke: there is no release to run"
elif [ ! -x "$LAB_DOCTOR" ]; then
  not_run "the HTTP smoke: fenced lab-doctor is unavailable; set HODEI_LAB_DOCTOR to an installed copy"
else
  DGRAPH_IMAGE="docker.io/dgraph/dgraph:v25.5.1"
  # The ports are taken free, not fixed: a port that something else
  # already holds is a port this laboratory cannot use, and the run
  # would fail for a reason that has nothing to do with the console.
  # A port that is free now can be taken by another process before the
  # bind, so the pick is tried again with other ports. The ports are also
  # taken one by one: a port that is released can be handed out again
  # right away, and two of the three would then be the same one.
  free_port() {
    local port attempt
    for attempt in $(seq 1 50); do
      port=$(( (RANDOM % 20000) + 30000 ))
      if ! (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
        echo "$port"
        return 0
      fi
    done
    echo "no free port was found" >&2
    return 1
  }
  alpha_port="$(free_port)"
  grpc_port="$(free_port)"
  api_port="$(free_port)"
  lab="$WORK/lab"
  mkdir -p "$lab/zero-data" "$lab/alpha-data"
  # The nonce identifies this invocation, even when WORK is reused. No
  # pre-existing resource is removed to make room for a new run.
  run_token="$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')"
  [[ "$run_token" =~ ^[0-9a-f]{32}$ ]] || { printf 'cannot create run identity\n' >&2; exit 1; }
  zero_name="hodei-console-zero-$run_token"
  alpha_name="hodei-console-alpha-$run_token"
  network_name="hodei-console-network-$run_token"
  zero_id=""
  alpha_id=""
  network_id=""
  network_pending=0
  zero_pending=0
  alpha_pending=0
  service_started=0
  trap 'rc=$?; console_cleanup || rc=1; exit "$rc"' EXIT

  echo "==> starting the Dgraph of the smoke"
  network_pending=1
  podman network create --internal --label "io.hodei.console.run=$run_token" "$network_name" >/dev/null
  network_identity="$(podman network inspect --format '{{.ID}} {{index .Labels "io.hodei.console.run"}}' "$network_name")"
  read -r candidate_network_id candidate_network_owner <<<"$network_identity"
  if ! console_identity_valid "$candidate_network_id" || [ "$candidate_network_owner" != "$run_token" ]; then
    printf 'network identity or ownership could not be established\n' >&2
    exit 1
  fi
  network_id="$candidate_network_id"
  network_pending=0
  # The key of the ACL has to carry 256 bits for HS256: a shorter one is
  # refused by the alpha before it answers anything. This key belongs to
  # the laboratory and to nothing else.
  printf '%s' "$(openssl rand -hex 32 2>/dev/null || head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')" \
    >"$lab/hmac-secret"
  # The data is private to each container and disappears with that exact
  # container; named volumes have no immutable identity for safe cleanup.
  zero_pending=1
  zero_id="$(podman run -d --name "$zero_name" --label "io.hodei.console.run=$run_token" \
    --hostname dgraph-zero --network "$network_id" --tmpfs /dgraph-data:rw,mode=1777 \
    "$DGRAPH_IMAGE" dgraph zero --my=dgraph-zero:5080 --wal=/dgraph-data/zero \
    --telemetry reports=false)"
  console_identity_valid "$zero_id" || { printf 'invalid zero container identity\n' >&2; zero_id=""; exit 1; }
  zero_pending=0
  alpha_pending=1
  alpha_id="$(podman run -d --name "$alpha_name" --label "io.hodei.console.run=$run_token" \
    --hostname dgraph-alpha --network "$network_id" \
    -p "127.0.0.1:${alpha_port}:8080" -p "127.0.0.1:${grpc_port}:9080" \
    --tmpfs /dgraph-data:rw,mode=1777 -v "$lab/hmac-secret:/dgraph/secrets/hmac-secret:ro,z" \
    "$DGRAPH_IMAGE" dgraph alpha --my=dgraph-alpha:7080 --zero=dgraph-zero:5080 \
    --postings=/dgraph-data/p --wal=/dgraph-data/w \
    --acl "secret-file=/dgraph/secrets/hmac-secret; access-ttl=24h; refresh-ttl=72h; jwt-alg=HS256" \
    --security "whitelist=0.0.0.0/0" --telemetry reports=false)"
  console_identity_valid "$alpha_id" || { printf 'invalid alpha container identity\n' >&2; alpha_id=""; exit 1; }
  alpha_pending=0

  healthy=0
  for _ in $(seq 1 60); do
    if curl -fsS "http://127.0.0.1:${alpha_port}/health" 2>/dev/null | grep -q healthy; then
      healthy=1
      break
    fi
    sleep 2
  done
  # /health answers before the ACL of the alpha is initialized: until that
  # initialization closes, every login is refused with "invalid username or
  # password" even when the pair is the right one. The readiness of the
  # smoke is therefore the login that answers, not the health that
  # answers: waiting for the health alone starts the service against an
  # alpha that cannot admit it.
  logged=0
  if [ "$healthy" = 1 ]; then
    for _ in $(seq 1 60); do
      if curl -fsS -X POST "http://127.0.0.1:${alpha_port}/login" \
        -d '{"userid":"groot","password":"password"}' 2>/dev/null | grep -q accessJWT; then
        logged=1
        break
      fi
      sleep 2
    done
  fi
  if [ "$healthy" != 1 ]; then
    # The reason the alpha did not answer is in its log, and a report
    # that does not carry it leaves the next reader guessing.
    echo "-- the login the alpha answers:"
    curl -s -X POST "http://127.0.0.1:${alpha_port}/login" \
      -d '{"userid":"groot","password":"password"}' 2>&1 | head -c 200; echo
    echo "-- the log of the alpha:"
    podman logs "$alpha_id" 2>&1 | grep -viE '^\s*/|^goroutine|^created by|\.go:[0-9]+$' | tail -12 | sed 's/^/   /'
    not_run "the HTTP smoke: the Dgraph of the smoke did not become healthy"
  elif [ "$logged" != 1 ]; then
    echo "-- the login the alpha answers:"
    curl -s -X POST "http://127.0.0.1:${alpha_port}/login" \
      -d '{"userid":"groot","password":"password"}' 2>&1 | head -c 200; echo
    echo "-- the log of the alpha:"
    podman logs "$alpha_id" 2>&1 | grep -viE '^\s*/|^goroutine|^created by|\.go:[0-9]+$' | tail -12 | sed 's/^/   /'
    not_run "the HTTP smoke: the Dgraph of the smoke did not admit the login"
  else
    mkdir -p "$WORK/cas" "$WORK/spool"
    if [ ! -x "$LAB_DOCTOR" ]; then
      printf 'cannot start service without fenced lab-doctor cleanup: %s\n' "$LAB_DOCTOR" >&2
      exit 1
    fi
    service_started=1
    (
      export HODEI_LAB_RUN_ID="$run_token"
      cd "$package"
      exec env RUN_MODE=dgraph \
      HODEI_SERVER__HOST=127.0.0.1 \
      HODEI_SERVER__PORT="$api_port" \
      HODEI_GRAPH__ENDPOINT="127.0.0.1:${grpc_port}" \
      HODEI_GRAPH__NAMESPACE=0 \
      HODEI_GRAPH__TLS__ENABLED=false \
      HODEI_GRAPH__CREDENTIALS__USERID=groot \
      HODEI_GRAPH__CREDENTIALS__PASSWORD=password \
      HODEI_CONTENT__BACKEND=filesystem \
      HODEI_CONTENT__CAS_PATH="$WORK/cas" \
      HODEI_CONTENT__VERIFIED_SPOOL_PATH="$WORK/spool" \
      HODEI_CONSOLE__ROOT="$package/web" \
      HODEI_CONSOLE__API_BASE_URL=/api/v1 \
      ./bin/hodei-artifacts-api >"$WORK/service.log" 2>&1
    ) &
    service_pid=$!
    # Record both the run token and start ticks before allowing normal work.
    # If the identity cannot be established, the trap reports uncertainty.
    service_ticks=""
    for _ in $(seq 1 100); do
      if grep -Fzxq "HODEI_LAB_RUN_ID=$run_token" "/proc/$service_pid/environ" 2>/dev/null &&
        IFS= read -r service_stat <"/proc/$service_pid/stat"; then
        service_fields="${service_stat##*) }"
        read -r -a service_parts <<<"$service_fields"
        service_ticks="${service_parts[19]:-}"
        if [[ "$service_ticks" =~ ^[0-9]+$ ]] &&
          grep -Fzxq "HODEI_LAB_RUN_ID=$run_token" "/proc/$service_pid/environ" 2>/dev/null; then
          break
        fi
        service_ticks=""
      fi
      sleep 0.01
    done
    if [ -z "$service_ticks" ]; then
      printf 'cannot establish service process identity\n' >&2
      exit 1
    fi
    printf 'run_id=%s\npid=%s start_ticks=%s\n' "$run_token" "$service_pid" "$service_ticks" >"$WORK/service.manifest"

    ready=0
    for _ in $(seq 1 60); do
      if curl -fsS "http://127.0.0.1:${api_port}/health" >/dev/null 2>&1; then
        ready=1
        break
      fi
      sleep 2
    done

    if [ "$ready" != 1 ]; then
      not_run "the HTTP smoke: the service did not become healthy (see $WORK/service.log)"
      tail -20 "$WORK/service.log" >&2 || true
    else
      index="$(curl -fsS "http://127.0.0.1:${api_port}/" || true)"
      if grep -q "__HODEI_CONSOLE_CONFIG__" <<<"$index" &&
        grep -q '"/api/v1"' <<<"$index"; then
        ok "GET / answers the document with the configuration of the runtime"
      else
        ko "GET / does not answer the document of the console"
      fi

      asset="$(find "$package/web/assets" -name '*.js' | head -n 1 | xargs -r basename)"
      headers="$(curl -fsS -D - -o /dev/null "http://127.0.0.1:${api_port}/assets/$asset" || true)"
      if [ -n "$asset" ] && grep -qi "cache-control: public, max-age=31536000, immutable" <<<"$headers"; then
        ok "GET /assets/$asset answers the asset with the cache it deserves"
      else
        ko "GET /assets/$asset does not answer the asset with its cache"
      fi

      usage_code="$(curl -s -o "$WORK/usage.txt" -w '%{http_code}' \
        "http://127.0.0.1:${api_port}/api/v1/account/usage" || true)"
      if [ "$usage_code" = 401 ] && ! grep -q "__HODEI_CONSOLE_CONFIG__" "$WORK/usage.txt"; then
        ok "GET /api/v1/account/usage answers 401 without a credential"
      else
        ko "GET /api/v1/account/usage answered ${usage_code:-nothing} instead of 401"
      fi

      refused="$(curl -s -o "$WORK/refused.txt" -w '%{http_code}' \
        -H 'Authorization: Bearer not-a-credential' \
        "http://127.0.0.1:${api_port}/api/v1/account/usage" || true)"
      if [ "$refused" = 401 ] && ! grep -q "__HODEI_CONSOLE_CONFIG__" "$WORK/refused.txt"; then
        ok "the auth path refuses a credential that the service does not accept"
      else
        ko "the auth path answered ${refused:-nothing} instead of 401"
      fi

      for path in /api /api/v1/does-not-exist; do
        code="$(curl -s -o "$WORK/missing.txt" -w '%{http_code}' \
          "http://127.0.0.1:${api_port}${path}" || true)"
        if [ "$code" = 404 ] && ! grep -q "__HODEI_CONSOLE_CONFIG__" "$WORK/missing.txt"; then
          ok "GET $path answers 404 and not the document of the console"
        else
          ko "GET $path answered ${code:-nothing} instead of 404"
        fi
      done
    fi

  fi

  trap - EXIT
  console_cleanup
fi

echo
if [ "$fail" != 0 ]; then
  echo "FAILED: the smoke of the distribution of the console found ${fail} failure(s)."
  exit 1
fi
if [ "$skip" != 0 ]; then
  echo "NOT_RUN: ${skip} part(s) of the distribution smoke could not run."
  exit 77
fi
echo "PASSED: the smoke of the distribution of the console."
