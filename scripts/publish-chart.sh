#!/usr/bin/env bash
# Publishes the Helm chart as an OCI artifact with its version derived
# from appVersion, in one pass (HSP-537, DIST-02):
#
#   helm package --version <appVersion> --app-version <appVersion>
#   helm push <package>.tgz oci://<registry-prefix>
#
# The derivation never edits charts/hodei-artifacts/Chart.yaml: the
# source keeps its static `version:` (0.3.0) and only the packaged
# archive carries `version: <appVersion>`, because helm package
# rewrites those two fields in the archive it writes. The DIST-03
# guard (Cargo.toml version == Chart.yaml appVersion == Containerfile
# ARG VERSION, checked in scripts/test-helm-chart.sh) is read, never
# written, here. Packaging stays reproducible exactly as HSP-269
# proved for the unflagged package: with SOURCE_DATE_EPOCH fixed, the
# same chart tree yields the same .tgz sha256 byte for byte, flags
# included (verified in scripts/test-helm-chart.sh alongside the
# original check).
#
# Version tags are immutable by convention in this repository: if the
# destination tag already resolves, the published package is pulled
# back by digest and compared byte for byte with the local package.
# Different bytes under the same version refuse the publication
# instead of moving the tag; identical bytes are an idempotent
# success (the receipt is rewritten, nothing is re-pushed). The
# pre-push resolve fails closed, like scripts/publish-release.sh:
# only an explicit registry "not found" (404, "...: not found" from
# oras) means the tag is free; any other resolve error (401/403, 5xx,
# network) aborts before anything is pushed. Accepted limit
# (TOCTOU): without a registry-side lock, another publisher could
# still move the tag between the check and the push; the post-push
# re-resolve and pull-back comparison detect that after the fact
# but cannot undo it.
#
# The registry digest is the OCI manifest digest helm push reports
# (and oras resolve confirms). It is NOT the sha256 of the .tgz: the
# receipt records both, because the .tgz sha256 is what proves the
# published bytes equal the locally packaged ones, and the manifest
# digest is what a client pins with `helm install oci://...@<digest>`.
#
# Usage: scripts/publish-chart.sh [--registry <prefix>] [--plain-http]
#                                  [--insecure] [--registry-config <path>]
#                                  [--chart <path>] [--out-dir <dir>]
#                                  [--source-date-epoch <seconds>]
#
#   --registry         destination OCI prefix without scheme, chart
#                      name or tag, for example
#                      ghcr.io/rubentxu/charts or
#                      localhost:5000/charts. The chart is published
#                      at oci://<prefix>/<chart-name>:<appVersion>.
#                      Default: $HODEI_CHART_REGISTRY, or
#                      ghcr.io/rubentxu/charts when neither the flag
#                      nor the environment set it (documented
#                      default; pushing there needs the operator's
#                      own login and is not exercised by the suites)
#   --plain-http       plain HTTP registry (loopback registries)
#   --insecure         skip TLS verification
#   --registry-config  helm/oras registry config file, passed to
#                      helm push/pull and oras resolve; without it
#                      both use their default login state, so the
#                      operator's `helm registry login` step stays
#                      manual and no credential is read here
#   --chart            chart directory to package (default:
#                      charts/hodei-artifacts)
#   --out-dir          where the package and the receipt are written
#                      (default: dist-chart/ in the repository root)
#   --source-date-epoch
#                      epoch stamped into the package; default is
#                      $SOURCE_DATE_EPOCH, else the HEAD commit time,
#                      else 0. A stable value keeps re-packaging the
#                      same tree byte-identical, which the
#                      immutability comparison above relies on
#
# Environment:
#   HODEI_CHART_REGISTRY   default --registry prefix
#   SOURCE_DATE_EPOCH      default --source-date-epoch
#
# Writes <out-dir>/chart-publication.json recording prefix, chart,
# version, package filename/sha256, registry digest and the pinned
# reference. That file is deliberately unsigned: there is no signed
# chart manifest to anchor to, so the receipt is an operator record
# of what was pushed, and the evidence that the bytes are the
# archive of this tree is the reproducible package sha256 above.
#
# No credential is handled here beyond handing an operator-supplied
# registry config to the tools. Publishing to GHCR needs the
# operator's own `helm registry login ghcr.io` (see
# charts/hodei-artifacts/README.md, "Publicacion OCI del chart");
# that path is documented, not exercised, by the local test suite
# (scripts/test-publish-chart.sh proves the mechanism against a
# loopback registry:2).

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
USAGE="usage: scripts/publish-chart.sh [--registry <prefix>] [--plain-http] [--insecure] [--registry-config <path>] [--chart <path>] [--out-dir <dir>] [--source-date-epoch <seconds>]"
DEFAULT_REGISTRY="${HODEI_CHART_REGISTRY:-ghcr.io/rubentxu/charts}"

REGISTRY_PREFIX="$DEFAULT_REGISTRY"
PLAIN_HTTP=0
INSECURE=0
REGISTRY_CONFIG=""
CHART_DIR="$ROOT/charts/hodei-artifacts"
OUT_DIR="$ROOT/dist-chart"
SOURCE_DATE_EPOCH_VALUE="${SOURCE_DATE_EPOCH:-}"
while [ $# -gt 0 ]; do
  case "$1" in
    --registry) [ $# -ge 2 ] || { echo "$USAGE" >&2; exit 1; }; REGISTRY_PREFIX="$2"; shift 2 ;;
    --plain-http) PLAIN_HTTP=1; shift ;;
    --insecure) INSECURE=1; shift ;;
    --registry-config) [ $# -ge 2 ] || { echo "$USAGE" >&2; exit 1; }; REGISTRY_CONFIG="$2"; shift 2 ;;
    --chart) [ $# -ge 2 ] || { echo "$USAGE" >&2; exit 1; }; CHART_DIR="$2"; shift 2 ;;
    --out-dir) [ $# -ge 2 ] || { echo "$USAGE" >&2; exit 1; }; OUT_DIR="$2"; shift 2 ;;
    --source-date-epoch) [ $# -ge 2 ] || { echo "$USAGE" >&2; exit 1; }; SOURCE_DATE_EPOCH_VALUE="$2"; shift 2 ;;
    -*) echo "$USAGE" >&2; exit 1 ;;
    *) echo "$USAGE" >&2; exit 1 ;;
  esac
done

case "$REGISTRY_PREFIX" in
  *@*|*://*) echo "error: --registry must be a bare prefix (no digest, no scheme): $REGISTRY_PREFIX" >&2; exit 1 ;;
esac
REGISTRY_PREFIX="${REGISTRY_PREFIX%/}"
# A colon is only legal as the registry port before the first slash.
# The prefix is a path the chart name is appended to, so it must not
# carry a tag itself.
python3 -I - "$REGISTRY_PREFIX" <<'PY' || exit 1
import re
import sys
repo = sys.argv[1]
if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*(?::[0-9]+)?(?:/[A-Za-z0-9][A-Za-z0-9._-]*)+", repo):
    print(f"error: --registry is not a bare repository prefix host/path: {repo}", file=sys.stderr)
    raise SystemExit(1)
PY

[ -f "$CHART_DIR/Chart.yaml" ] || { echo "error: no Chart.yaml in chart directory: $CHART_DIR" >&2; exit 1; }
CHART_DIR="$(cd "$CHART_DIR" && pwd)"

for tool in helm oras python3 sha256sum; do
  command -v "$tool" >/dev/null 2>&1 || { echo "error: $tool is required" >&2; exit 1; }
done

# --- 1. Read the chart identity; derive the release version ------------------
#
# appVersion is the one product version the DIST-03 guard keeps equal
# to Cargo.toml. The published chart version is that same value, so
# `helm install oci://... --version <appVersion>` and the image the
# chart installs by default (tag falls back to .Chart.AppVersion)
# name the same release. Chart.yaml is only read here.

CHART_NAME="$(sed -n 's/^name:[[:space:]]*//p' "$CHART_DIR/Chart.yaml" | head -n 1 | tr -d '"')"
APP_VERSION="$(sed -n 's/^appVersion:[[:space:]]*//p' "$CHART_DIR/Chart.yaml" | head -n 1 | tr -d '"')"
[ -n "$CHART_NAME" ] || { echo "error: Chart.yaml declares no name" >&2; exit 1; }
if ! grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.-]+)?$' <<<"$APP_VERSION"; then
  echo "error: Chart.yaml appVersion is not a version: $APP_VERSION" >&2
  exit 1
fi
VERSION="$APP_VERSION"
FULL_REPOSITORY="${REGISTRY_PREFIX}/${CHART_NAME}"

if [ -z "$SOURCE_DATE_EPOCH_VALUE" ]; then
  SOURCE_DATE_EPOCH_VALUE="$(git -C "$ROOT" log -1 --format=%ct 2>/dev/null || true)"
fi
case "$SOURCE_DATE_EPOCH_VALUE" in
  ''|*[!0-9]*) SOURCE_DATE_EPOCH_VALUE=0 ;;
esac

# --- Common tool flags -------------------------------------------------------

HELM_FLAGS=()
ORAS_FLAGS=()
if [ "$PLAIN_HTTP" -eq 1 ]; then
  HELM_FLAGS+=(--plain-http)
  ORAS_FLAGS+=(--plain-http)
fi
if [ "$INSECURE" -eq 1 ]; then
  HELM_FLAGS+=(--insecure-skip-tls-verify)
  ORAS_FLAGS+=(--insecure)
fi
if [ -n "$REGISTRY_CONFIG" ]; then
  [ -f "$REGISTRY_CONFIG" ] || { echo "error: --registry-config not found: $REGISTRY_CONFIG" >&2; exit 1; }
  HELM_FLAGS+=(--registry-config "$REGISTRY_CONFIG")
  ORAS_FLAGS+=(--registry-config "$REGISTRY_CONFIG")
fi

# --- 2. Package with the derived version (source untouched) ------------------

mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"
echo "==> packaging $CHART_NAME $VERSION (source_date_epoch $SOURCE_DATE_EPOCH_VALUE)"
SOURCE_DATE_EPOCH="$SOURCE_DATE_EPOCH_VALUE" helm package "$CHART_DIR" \
  --version "$VERSION" --app-version "$APP_VERSION" -d "$OUT_DIR" >/dev/null
PACKAGE_FILE="${CHART_NAME}-${VERSION}.tgz"
[ -f "$OUT_DIR/$PACKAGE_FILE" ] || { echo "error: helm package did not produce $PACKAGE_FILE" >&2; exit 1; }
PACKAGE_SHA256="$(sha256sum "$OUT_DIR/$PACKAGE_FILE" | cut -d' ' -f1)"
PACKAGED_VERSION="$(tar -xzOf "$OUT_DIR/$PACKAGE_FILE" "${CHART_NAME}/Chart.yaml" | sed -n 's/^version:[[:space:]]*//p' | head -n 1 | tr -d '"')"
if [ "$PACKAGED_VERSION" != "$VERSION" ]; then
  echo "error: packaged Chart.yaml version $PACKAGED_VERSION != derived $VERSION" >&2
  exit 1
fi
echo "    package $PACKAGE_FILE sha256 $PACKAGE_SHA256"

# --- 3. Fail-closed pre-resolve of the version tag ---------------------------
#
# Same contract as publish-release.sh: only an explicit registry
# "not found" (404) means the tag is free. Any other resolve error
# (401/403, 5xx, network failure) aborts BEFORE anything is pushed,
# because reading it as "free" could silently move an existing tag.
# oras surfaces a registry 404 on stderr as "...: not found" with
# exit 1 (verified against registry:2 with oras 1.2.x, both for a
# missing tag and for a repository that does not exist yet; an
# unreachable registry reads "connection refused" instead).
# TOCTOU limit, accepted and documented: between this check and the
# push another publisher could still move the tag, since the
# registry offers no lock here. The post-push pull-back comparison
# below detects a moved tag after the fact; it cannot undo it.

echo "==> checking ${FULL_REPOSITORY}:${VERSION} before pushing"
EXISTING_DIGEST=""
RESOLVE_OUTPUT=""
if RESOLVE_OUTPUT="$(oras resolve "${ORAS_FLAGS[@]}" --no-tty "${FULL_REPOSITORY}:${VERSION}" 2>&1)"; then
  EXISTING_DIGEST="$(printf '%s' "$RESOLVE_OUTPUT" | grep -Eo 'sha256:[0-9a-f]{64}' | head -n 1 || true)"
  if [ -z "$EXISTING_DIGEST" ]; then
    echo "error: oras resolve reported no digest for ${FULL_REPOSITORY}:${VERSION}; refusing to publish (fail-closed)" >&2
    [ -n "$RESOLVE_OUTPUT" ] && printf '%s\n' "$RESOLVE_OUTPUT" >&2
    exit 1
  fi
else
  case "$RESOLVE_OUTPUT" in
    *": not found"*|*"404 Not Found"*|*"MANIFEST_UNKNOWN"*|*"NAME_UNKNOWN"*|*"manifest unknown"*|*"name unknown"*)
      EXISTING_DIGEST=""
      ;;
    *)
      echo "error: cannot check whether tag ${FULL_REPOSITORY}:${VERSION} already exists; refusing to publish instead of risking moving it (fail-closed):" >&2
      [ -n "$RESOLVE_OUTPUT" ] && printf '%s\n' "$RESOLVE_OUTPUT" >&2
      exit 1
      ;;
  esac
fi

REGISTRY_DIGEST=""
if [ -n "$EXISTING_DIGEST" ]; then
  # The tag is taken. The only honest re-publication is the same
  # bytes: pull them back by digest and compare with the package
  # just built from this tree. Different bytes under this version
  # are refused, because version tags are immutable here.
  echo "    tag exists at $EXISTING_DIGEST; comparing published bytes with the local package"
  PULL_DIR="$(mktemp -d)"
  trap 'rm -rf "$PULL_DIR"' EXIT
  helm pull "oci://${FULL_REPOSITORY}@${EXISTING_DIGEST}" "${HELM_FLAGS[@]}" \
    -d "$PULL_DIR" >/dev/null 2>&1 \
    || { echo "error: cannot pull the already-published package by digest $EXISTING_DIGEST; refusing to publish (fail-closed)" >&2; exit 1; }
  PULLED_FILE="$(find "$PULL_DIR" -maxdepth 1 -name '*.tgz' | head -n 1)"
  [ -n "$PULLED_FILE" ] || { echo "error: pull by digest produced no package" >&2; exit 1; }
  PULLED_SHA256="$(sha256sum "$PULLED_FILE" | cut -d' ' -f1)"
  if [ "$PULLED_SHA256" != "$PACKAGE_SHA256" ]; then
    echo "error: tag ${FULL_REPOSITORY}:${VERSION} already exists with different bytes (package sha256 $PULLED_SHA256 != local $PACKAGE_SHA256): version tags are immutable, refusing to move it" >&2
    exit 1
  fi
  echo "    identical bytes already published; nothing to push"
  REGISTRY_DIGEST="$EXISTING_DIGEST"
else
  # --- 4. Push, then prove the registry holds the local bytes ----------------

  echo "==> publishing ${FULL_REPOSITORY}:${VERSION}"
  PUSH_OUTPUT="$(helm push "$OUT_DIR/$PACKAGE_FILE" "oci://${REGISTRY_PREFIX}" "${HELM_FLAGS[@]}" 2>&1)" || {
    echo "error: helm push failed:" >&2
    printf '%s\n' "$PUSH_OUTPUT" >&2
    exit 1
  }
  printf '%s\n' "$PUSH_OUTPUT"
  PUSHED_DIGEST="$(printf '%s' "$PUSH_OUTPUT" | grep -Eo 'sha256:[0-9a-f]{64}' | head -n 1 || true)"

  TAG_OUTPUT="$(oras resolve "${ORAS_FLAGS[@]}" --no-tty "${FULL_REPOSITORY}:${VERSION}" 2>&1)" || {
    echo "error: cannot re-resolve tag ${FULL_REPOSITORY}:${VERSION} after pushing: $TAG_OUTPUT" >&2
    exit 1
  }
  REGISTRY_DIGEST="$(printf '%s' "$TAG_OUTPUT" | grep -Eo 'sha256:[0-9a-f]{64}' | head -n 1 || true)"
  if [ -z "$REGISTRY_DIGEST" ]; then
    echo "error: oras resolve reported no digest for ${FULL_REPOSITORY}:${VERSION} after pushing" >&2
    exit 1
  fi
  if [ -n "$PUSHED_DIGEST" ] && [ "$PUSHED_DIGEST" != "$REGISTRY_DIGEST" ]; then
    echo "error: pushed digest $PUSHED_DIGEST != tag digest $REGISTRY_DIGEST after pushing" >&2
    exit 1
  fi
  echo "    registry digest: ${FULL_REPOSITORY}@${REGISTRY_DIGEST}"

  # Pull back by digest and compare bytes: the registry must hold
  # exactly the package built above, not a re-serialized variant.
  PULL_DIR="$(mktemp -d)"
  trap 'rm -rf "$PULL_DIR"' EXIT
  helm pull "oci://${FULL_REPOSITORY}@${REGISTRY_DIGEST}" "${HELM_FLAGS[@]}" \
    -d "$PULL_DIR" >/dev/null
  PULLED_FILE="$(find "$PULL_DIR" -maxdepth 1 -name '*.tgz' | head -n 1)"
  [ -n "$PULLED_FILE" ] || { echo "error: pull-back by digest produced no package" >&2; exit 1; }
  PULLED_SHA256="$(sha256sum "$PULLED_FILE" | cut -d' ' -f1)"
  if [ "$PULLED_SHA256" != "$PACKAGE_SHA256" ]; then
    echo "error: published bytes diverge from the local package (pulled sha256 $PULLED_SHA256 != local $PACKAGE_SHA256)" >&2
    exit 1
  fi
  echo "    pull-back ok: published bytes == local package"
fi

# --- 5. Operator receipt -------------------------------------------------------

python3 -I - "$OUT_DIR/chart-publication.json" "$REGISTRY_PREFIX" \
  "$CHART_NAME" "$VERSION" "$APP_VERSION" "$PACKAGE_FILE" "$PACKAGE_SHA256" \
  "$REGISTRY_DIGEST" "$SOURCE_DATE_EPOCH_VALUE" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" <<'PY'
import json
import sys

(out_path, prefix, chart, version, app_version, package_file,
 package_sha256, digest, epoch, published_at) = sys.argv[1:11]
doc = {
    "schema": "hodei-chart-publication/v1",
    "repository": prefix,
    "chart": chart,
    "version": version,
    "appVersion": app_version,
    "package": {"filename": package_file, "sha256": package_sha256},
    "digest": digest,
    "reference": f"oci://{prefix}/{chart}@{digest}",
    "source_date_epoch": int(epoch),
    "published_at": published_at,
    "honest_limits": (
        "chart-publication.json is unsigned and is an operator receipt, "
        "not a trust anchor. The published package bytes are proven by "
        "their reproducible sha256 (same chart tree and same "
        "SOURCE_DATE_EPOCH rebuild the same package); pin installs by "
        "the registry digest in this receipt."
    ),
}
with open(out_path, "w", encoding="utf-8") as f:
    json.dump(doc, f, indent=2)
    f.write("\n")
print(f"publication receipt: {out_path} (unsigned operator receipt)")
print(f"  {doc['reference']}  (tag :{version})")
print(f"  install: helm install <release> oci://{prefix}/{chart} --version {version}")
print(f"  pinned:  helm install <release> oci://{prefix}/{chart}@{digest}")
PY
