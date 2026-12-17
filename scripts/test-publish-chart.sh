#!/usr/bin/env bash
# Suite for scripts/publish-chart.sh (HSP-537, DIST-02): the chart is
# packaged with its version derived from appVersion (no hand edit of
# Chart.yaml), published to a loopback registry:2 over OCI, pulled
# back by digest with byte-identical package content, and rehearsed
# as an install from the OCI reference alone (no git checkout), plus
# the immutability and fail-closed negatives of the publication.
#
# A loopback registry:2 (podman) is the real registry, the same
# pattern as scripts/test-publish-release.sh. GHCR is never
# contacted: publishing there needs operator credentials and stays a
# documented manual step (charts/hodei-artifacts/README.md,
# "Publicacion OCI del chart"). The install rehearsal is
# client-side (helm template / install --dry-run=client straight
# from the oci://...@digest reference): this suite never touches a
# cluster, exactly like scripts/test-helm-chart.sh.
#
# Usage: scripts/test-publish-chart.sh
# Environment:
#   HODEI_CHART_PUBLISH_KEEP=1   keep the work directory on exit

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PUBLISH="$ROOT/scripts/publish-chart.sh"
CHART="$ROOT/charts/hodei-artifacts"

for tool in helm oras podman curl python3 sha256sum tar; do
  command -v "$tool" >/dev/null 2>&1 || { echo "FAIL: $tool is required" >&2; exit 1; }
done

WORK="$(mktemp -d)"
REG_NAME="hodei-chart-test-$$"
cleanup() {
  podman rm -f "$REG_NAME" >/dev/null 2>&1 || true
  if [ "${HODEI_CHART_PUBLISH_KEEP:-0}" != "1" ]; then
    rm -rf "$WORK"
  else
    echo "kept workdir: $WORK (registry container removed)"
  fi
  return 0
}
trap cleanup EXIT

PASS=0
fail() { echo "FAIL: $*" >&2; exit 1; }
ok() { PASS=$((PASS + 1)); echo "ok - $*"; }

CARGO_VERSION="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$ROOT/Cargo.toml" | head -n 1)"
APP_VERSION="$(sed -n 's/^appVersion:[[:space:]]*//p' "$CHART/Chart.yaml" | head -n 1 | tr -d '"')"
CHART_VERSION="$(sed -n 's/^version:[[:space:]]*//p' "$CHART/Chart.yaml" | head -n 1 | tr -d '"')"
VERSION="$APP_VERSION"
[ -n "$VERSION" ] && [ "$VERSION" = "$CARGO_VERSION" ] \
  || fail "appVersion $APP_VERSION != Cargo version $CARGO_VERSION (DIST-03 premise)"
CHART_YAML_SHA_BEFORE="$(sha256sum "$CHART/Chart.yaml" | cut -d' ' -f1)"
CREDS=(--set graph.credentials.existingSecret=hodei-dgraph-credentials
       --set graph.tls.caConfigMap=hodei-dgraph-ca
       --set graph.endpoint=alpha.example.invalid:9080)
normalize_versions() {
  sed -e "s/hodei-artifacts-$CHART_VERSION/hodei-artifacts-NORMALIZED/g" \
      -e "s/hodei-artifacts-$VERSION/hodei-artifacts-NORMALIZED/g" <<<"$1"
}

# --- Loopback registry:2 -------------------------------------------------------

podman pull -q docker.io/library/registry:2 >/dev/null 2>&1 \
  || fail "could not pull docker.io/library/registry:2 (mechanism unproven without a real registry)"
PORT="$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')"
podman rm -f "$REG_NAME" >/dev/null 2>&1 || true
podman run -d --name "$REG_NAME" -p "127.0.0.1:${PORT}:5000" \
  docker.io/library/registry:2 >/dev/null \
  || fail "could not start the loopback registry:2 container"
REGISTRY_UP=0
for _ in $(seq 1 30); do
  if curl -fsS "http://127.0.0.1:${PORT}/v2/" >/dev/null 2>&1; then REGISTRY_UP=1; break; fi
  sleep 1
done
[ "$REGISTRY_UP" -eq 1 ] || fail "loopback registry did not answer on 127.0.0.1:$PORT"
PFX="127.0.0.1:${PORT}/charts"
FULL="${PFX}/hodei-artifacts"
ok "loopback registry:2 answering at $PFX"

# --- Publish: derived version, receipt records the digest ----------------------

OUT="$WORK/out"
"$PUBLISH" --registry "$PFX" --plain-http --out-dir "$OUT" \
  --source-date-epoch 1700000000 > "$WORK/publish.log" 2>&1 \
  || { cat "$WORK/publish.log" >&2; fail "publish-chart.sh failed"; }
cat "$WORK/publish.log"

PACKAGE_SHA="$(sha256sum "$OUT/hodei-artifacts-$VERSION.tgz" | cut -d' ' -f1)"
DIGEST="$(python3 -I - "$OUT/chart-publication.json" "$VERSION" "$CARGO_VERSION" "$PACKAGE_SHA" "$FULL" <<'PY' \
  || fail "chart-publication.json does not record version/digest/package sha256"
import json
import sys
doc = json.load(open(sys.argv[1], encoding="utf-8"))
version, cargo, package_sha, full = sys.argv[2:6]
assert doc["schema"] == "hodei-chart-publication/v1", doc.get("schema")
assert doc["version"] == version == cargo, (doc["version"], version, cargo)
assert doc["appVersion"] == version, doc["appVersion"]
assert doc["package"]["filename"] == f"hodei-artifacts-{version}.tgz", doc["package"]
assert doc["package"]["sha256"] == package_sha, (doc["package"], package_sha)
assert doc["digest"].startswith("sha256:") and len(doc["digest"]) == 71, doc["digest"]
assert doc["reference"] == f"oci://{full}@{doc['digest']}", doc["reference"]
print(doc["digest"])
PY
)"
ok "chart-publication.json records version $VERSION, package sha256 and digest $DIGEST"

[ "$(sha256sum "$CHART/Chart.yaml" | cut -d' ' -f1)" = "$CHART_YAML_SHA_BEFORE" ] \
  || fail "publish-chart.sh modified the source Chart.yaml"
ok "source Chart.yaml untouched by the publication (derivation is package-only)"

REG_DIGEST="$(oras resolve --plain-http --no-tty "${FULL}:${VERSION}")"
[ "$REG_DIGEST" = "$DIGEST" ] \
  || fail "registry tag digest $REG_DIGEST != receipt digest $DIGEST"
ok "registry tag :$VERSION resolves to the receipt digest"

# --- Pull back by digest: bytes and render --------------------------------------

PULL_DIR="$WORK/pull"
mkdir -p "$PULL_DIR"
helm pull "oci://${FULL}@${DIGEST}" --plain-http -d "$PULL_DIR" >/dev/null 2>&1 \
  || fail "helm pull by digest failed"
PULLED_SHA="$(sha256sum "$PULL_DIR"/*.tgz | cut -d' ' -f1)"
[ "$PULLED_SHA" = "$PACKAGE_SHA" ] \
  || fail "pulled package sha256 $PULLED_SHA != published package $PACKAGE_SHA"
ok "helm pull oci://...@<digest> returns the published package byte for byte"

mkdir -p "$WORK/untar"
helm pull "oci://${FULL}@${DIGEST}" --plain-http --untar --untardir "$WORK/untar" >/dev/null 2>&1 \
  || fail "helm pull --untar by digest failed"
SRC_RENDER="$(helm template t "$CHART" "${CREDS[@]}")"
PULLED_RENDER="$(helm template t "$WORK/untar/hodei-artifacts" "${CREDS[@]}")"
if ! diff <(normalize_versions "$SRC_RENDER") <(normalize_versions "$PULLED_RENDER") > "$WORK/render.diff"; then
  cat "$WORK/render.diff" >&2
  fail "pulled chart renders differently from the source tree beyond chart-version fields"
fi
ok "pulled chart renders like the source tree except the chart-version fields"

# --- Install rehearsal without checkout -----------------------------------------
#
# The client has no git tree here: helm resolves the oci://...@digest
# reference against the registry and renders from it directly.
# --dry-run=client keeps the suite cluster-free (the server-side
# rehearsal against hodei-lab is manual evidence, not this suite).

DIRECT_RENDER="$(helm template t "oci://${FULL}@${DIGEST}" --plain-http "${CREDS[@]}" 2>/dev/null)" \
  || fail "helm template from the oci://...@digest reference failed"
grep -q "kind: Deployment" <<<"$DIRECT_RENDER" \
  || fail "helm template from the OCI reference rendered no Deployment"
ok "helm template straight from oci://...@<digest> renders without a checkout"

if ! helm install t "oci://${FULL}@${DIGEST}" --plain-http --dry-run=client \
      --kubeconfig /nonexistent "${CREDS[@]}" > "$WORK/dry-run.log" 2>&1; then
  cat "$WORK/dry-run.log" >&2
  fail "helm install --dry-run=client from the oci://...@<digest> reference failed"
fi
grep -q "kind: Deployment" "$WORK/dry-run.log" \
  || { cat "$WORK/dry-run.log" >&2; fail "dry-run install rendered no Deployment"; }
ok "helm install --dry-run=client oci://...@<digest> renders the release without a checkout"

# --- Idempotent re-publication of identical bytes --------------------------------

OUT2="$WORK/out2"
"$PUBLISH" --registry "$PFX" --plain-http --out-dir "$OUT2" \
  --source-date-epoch 1700000000 > "$WORK/republish-same.log" 2>&1 \
  || { cat "$WORK/republish-same.log" >&2; fail "re-publishing identical bytes was refused"; }
grep -q "identical bytes already published" "$WORK/republish-same.log" \
  || { cat "$WORK/republish-same.log" >&2; fail "idempotent path not taken for identical bytes"; }
REG_DIGEST_AFTER="$(oras resolve --plain-http --no-tty "${FULL}:${VERSION}")"
[ "$REG_DIGEST_AFTER" = "$DIGEST" ] \
  || fail "tag moved on identical re-publication: $REG_DIGEST_AFTER != $DIGEST"
ok "re-publishing identical bytes is idempotent and the digest does not move"

# --- Negative: different bytes under the same version -----------------------------

OTHER_CHART="$WORK/chart-other"
mkdir -p "$OTHER_CHART"
cp -R "$CHART"/. "$OTHER_CHART"/
printf '\n# byte change under the same version (test negative)\n' >> "$OTHER_CHART/values.yaml"
if "$PUBLISH" --registry "$PFX" --plain-http --chart "$OTHER_CHART" \
      --out-dir "$WORK/out-other" --source-date-epoch 1700000000 \
      > "$WORK/republish-other.log" 2>&1; then
  fail "publish-chart moved an existing version tag to different bytes"
fi
grep -q "version tags are immutable" "$WORK/republish-other.log" \
  || { cat "$WORK/republish-other.log" >&2; fail "tag-immutability refusal had the wrong reason"; }
REG_DIGEST_AFTER="$(oras resolve --plain-http --no-tty "${FULL}:${VERSION}")"
[ "$REG_DIGEST_AFTER" = "$DIGEST" ] \
  || fail "tag moved despite the immutability refusal: $REG_DIGEST_AFTER != $DIGEST"
ok "negative: different bytes under version $VERSION are refused and the tag does not move"

# --- Negative: resolve error fails closed before pushing ---------------------------

REAL_ORAS="$(command -v oras)" || fail "oras not found (setup)"
mkdir -p "$WORK/fakebin"
cat > "$WORK/fakebin/oras" <<EOF
#!/usr/bin/env bash
# Deterministic stand-in for a failing registry resolve: every other
# oras call delegates to the real binary. The reference is the last
# argument publish-chart.sh passes to resolve.
if [ "\${1:-}" = "resolve" ]; then
  ref="\${@: -1}"
  echo "Error response from registry: failed to resolve digest: \${ref}: unauthorized" >&2
  exit 1
fi
exec "$REAL_ORAS" "\$@"
EOF
chmod +x "$WORK/fakebin/oras"
if PATH="$WORK/fakebin:$PATH" "$PUBLISH" --registry "$PFX" --plain-http \
      --out-dir "$WORK/out-fake" --source-date-epoch 1700000000 \
      > "$WORK/failclosed.log" 2>&1; then
  fail "publish-chart treated a resolve error as a free tag and pushed"
fi
grep -q "fail-closed" "$WORK/failclosed.log" \
  || { cat "$WORK/failclosed.log" >&2; fail "fail-closed refusal had the wrong reason"; }
REG_DIGEST_AFTER="$(oras resolve --plain-http --no-tty "${FULL}:${VERSION}")"
[ "$REG_DIGEST_AFTER" = "$DIGEST" ] \
  || fail "tag moved despite the failed resolve: $REG_DIGEST_AFTER != $DIGEST"
ok "negative: a resolve error (401-shaped) aborts before pushing and the tag does not move"

echo
echo "PASS: $PASS checks (chart publication + pull by digest + negatives)"
