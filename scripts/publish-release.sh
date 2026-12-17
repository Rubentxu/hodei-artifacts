#!/usr/bin/env bash
# Publishes a verified local release dist/ to an OCI registry in one pass:
# the image first (by its signed archive manifest digest), then the SBOMs
# (SPDX and CycloneDX) and the SLSA provenance as attestations referable by
# that digest (HSP-536, DIST-01).
#
# Before pushing anything, the local bundle is verified with
# scripts/verify-release.sh: publishing an unverified dist would put the
# registry in the position of vouching for bytes nobody checked. The image
# is copied with `skopeo copy --preserve-digests` from the OCI layout in
# the dist archive (extracted to a temporary layout directory), so the
# manifest digest the registry stores is byte-for-byte the
# `oci.archive_manifest_digest` the signed manifest.json declares (a plain
# skopeo copy re-serializes the manifest and changes its digest; the
# `oci.digest` of `podman inspect` is a local-store digest and is never
# used as the registry pin). Attestations are attached with oras using the
# OCI referrers tag fallback scheme (tag `sha256-<subject-digest>`), which
# registry:2 and GHCR both serve; `--distribution-spec v1.1-referrers-api`
# selects the native Referrers API where the registry supports it. The
# attestation blobs keep the exact bytes of the files in dist/, so their
# sha256 still matches the signed manifest.
#
# The image is pushed under a throwaway tag named after its own
# digest, verified against the signed digest and given its
# attestations before the version tag is applied last from the
# verified digest, so a divergent digest after the copy cannot burn
# the version tag. (A digest-addressed first push is not used:
# skopeo 1.25.1 against registry:2 fails it on a repository that
# does not exist yet with "determining repository tags: repository
# name not known to registry".) The throwaway tag may remain in the
# registry after a successful publication; it points at the same
# verified digest and carries no version promise.
#
# Version tags are immutable by convention in this repository: if the
# destination tag already resolves to a different digest, publishing fails
# instead of silently moving the tag. The check fails closed: only an
# explicit registry "not found" (404, "...: not found" from oras) means
# the tag is free; any other resolve error (401/403, 5xx, network)
# aborts before anything is copied. Accepted limit (TOCTOU): without a
# registry-side lock, another publisher could still move the tag
# between the check and its application; the post-copy re-check
# detects that after the fact but cannot undo it. The cargo SPDX SBOM is not attached:
# its subject is Cargo.lock, not the image; it travels in the signed local
# bundle like the license matrix.
#
# Usage: scripts/publish-release.sh --registry <repository>
#                                  [--tag <tag>] [--plain-http] [--insecure]
#                                  [--distribution-spec <spec>]
#                                  [--auth-file <path>] <dist-directory>
#
#   <repository>   destination repository without tag or digest, for
#                  example ghcr.io/rubentxu/hodei-artifacts-api or
#                  localhost:5000/hodei-artifacts-api
#   --tag          defaults to the manifest version for a single-architect-
#                  ure dist, or `<version>-<arch>` per image when the dist
#                  carries several architectures
#   --plain-http   plain HTTP registry (loopback registries); implies
#                  --dest-tls-verify=false for skopeo
#   --insecure     skip TLS verification (oras --insecure)
#   --auth-file    registry credentials file, passed to skopeo --authfile
#                  and oras --registry-config; without it both tools use
#                  their default login state, so the operator's manual
#                  `oras login`/`podman login` step stays manual and no
#                  credential is read from dist/ or from this script
#
# Environment:
#   HODEI_ALLOW_DIRTY_TREE=1   forwarded to verify-release.sh
#                              (--allow-dirty-tree) for a knowingly
#                              unofficial build
#
# Writes <dist>/publication.json recording repository, tag, digest and
# attestation manifest digests. That file is deliberately NOT signed and
# NOT listed in SHA256SUMS: the trust anchor stays the signed manifest;
# publication.json is an operator receipt, never evidence by itself.
#
# No credential is handled here beyond handing an operator-supplied auth
# file to the tools. Publishing to GHCR needs the operator's own login
# (see charts/hodei-artifacts/README.md, "La imagen que instala este
# chart"); that path is documented, not exercised, by the local test
# suite (scripts/test-publish-release.sh proves the mechanism against a
# loopback registry:2).

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
USAGE="usage: scripts/publish-release.sh --registry <repository> [--tag <tag>] [--plain-http] [--insecure] [--distribution-spec <spec>] [--auth-file <path>] <dist-directory>"

REPOSITORY=""
TAG=""
PLAIN_HTTP=0
INSECURE=0
DIST_SPEC="v1.1-referrers-tag"
AUTH_FILE=""
while [ $# -gt 0 ]; do
  case "$1" in
    --registry) [ $# -ge 2 ] || { echo "$USAGE" >&2; exit 1; }; REPOSITORY="$2"; shift 2 ;;
    --tag) [ $# -ge 2 ] || { echo "$USAGE" >&2; exit 1; }; TAG="$2"; shift 2 ;;
    --plain-http) PLAIN_HTTP=1; shift ;;
    --insecure) INSECURE=1; shift ;;
    --distribution-spec) [ $# -ge 2 ] || { echo "$USAGE" >&2; exit 1; }; DIST_SPEC="$2"; shift 2 ;;
    --auth-file) [ $# -ge 2 ] || { echo "$USAGE" >&2; exit 1; }; AUTH_FILE="$2"; shift 2 ;;
    --) shift; break ;;
    -*) echo "$USAGE" >&2; exit 1 ;;
    *) break ;;
  esac
done

DIST_DIR="${1:-}"
if [ -z "$REPOSITORY" ] || [ -z "$DIST_DIR" ] || [ ! -d "$DIST_DIR" ]; then
  echo "$USAGE" >&2
  exit 1
fi
case "$REPOSITORY" in
  *@*|*://*) echo "error: --registry must be a bare repository (no digest, no scheme): $REPOSITORY" >&2; exit 1 ;;
esac
# A colon is only legal as the registry port before the first slash. The
# repository part (after the first slash) must not carry a tag.
python3 -I - "$REPOSITORY" <<'PY' || exit 1
import re
import sys
repo = sys.argv[1]
# host[:port][/path...] with no tag on the last path component.
if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*(?::[0-9]+)?(?:/[A-Za-z0-9][A-Za-z0-9._-]*)+", repo):
    print(f"error: --registry is not a bare repository host/path: {repo}", file=sys.stderr)
    raise SystemExit(1)
PY

for tool in skopeo oras python3 sha256sum; do
  command -v "$tool" >/dev/null 2>&1 || { echo "error: $tool is required" >&2; exit 1; }
done

DIST_DIR="$(cd "$DIST_DIR" && pwd)"

# --- Common tool flags -------------------------------------------------------

SKOPEO_DEST_FLAGS=()
SKOPEO_SRC_FLAGS=()
SKOPEO_INSPECT_FLAGS=()
ORAS_FLAGS=()
if [ "$PLAIN_HTTP" -eq 1 ]; then
  SKOPEO_DEST_FLAGS+=(--dest-tls-verify=false)
  SKOPEO_SRC_FLAGS+=(--src-tls-verify=false)
  SKOPEO_INSPECT_FLAGS+=(--tls-verify=false)
  ORAS_FLAGS+=(--plain-http)
fi
if [ "$INSECURE" -eq 1 ]; then
  SKOPEO_DEST_FLAGS+=(--dest-tls-verify=false)
  SKOPEO_SRC_FLAGS+=(--src-tls-verify=false)
  SKOPEO_INSPECT_FLAGS+=(--tls-verify=false)
  ORAS_FLAGS+=(--insecure)
fi
if [ -n "$AUTH_FILE" ]; then
  [ -f "$AUTH_FILE" ] || { echo "error: --auth-file not found: $AUTH_FILE" >&2; exit 1; }
  SKOPEO_DEST_FLAGS+=(--dest-authfile "$AUTH_FILE")
  SKOPEO_SRC_FLAGS+=(--src-authfile "$AUTH_FILE")
  SKOPEO_INSPECT_FLAGS+=(--authfile "$AUTH_FILE")
  ORAS_FLAGS+=(--registry-config "$AUTH_FILE")
fi

# --- 1. Verify the local dist before anything is pushed ----------------------

echo "==> verifying the local dist before publishing"
VERIFY_ARGS=()
if [ -f "$DIST_DIR/release-bundle.json" ]; then
  VERIFY_ARGS+=(--require-bundle)
fi
if [ "${HODEI_ALLOW_DIRTY_TREE:-0}" = "1" ]; then
  VERIFY_ARGS+=(--allow-dirty-tree)
fi
"$ROOT/scripts/verify-release.sh" "${VERIFY_ARGS[@]}" "$DIST_DIR"

# --- 2. Read the signed manifests --------------------------------------------

MANIFESTS=()
while IFS= read -r m; do MANIFESTS+=("$m"); done \
  < <(find "$DIST_DIR" -maxdepth 1 -name '*.manifest.json' | sort)
[ "${#MANIFESTS[@]}" -ge 1 ] || { echo "error: no *.manifest.json in $DIST_DIR" >&2; exit 1; }
if [ "${#MANIFESTS[@]}" -gt 1 ] && [ -n "$TAG" ]; then
  echo "error: --tag with a multi-architecture dist would pin several digests under one tag; publish per-architecture dists or omit --tag" >&2
  exit 1
fi

PUBLISHED_TSV="$(mktemp)"
trap 'rm -f "$PUBLISHED_TSV"' EXIT

ATTESTATION_TYPES=(
  "spdx|application/vnd.hodei.sbom.spdx+json|application/vnd.spdx+json"
  "cyclonedx|application/vnd.hodei.sbom.cyclonedx+json|application/vnd.cyclonedx+json"
  "provenance|application/vnd.hodei.provenance.slsa+json|application/vnd.in-toto+json"
)

for manifest_path in "${MANIFESTS[@]}"; do
  # Extract every field the publication is bound by, from the signed
  # manifest only. Nothing here trusts file names beyond the manifest.
  read -r VERSION ARCH COMMIT IMAGE_ARCHIVE ARCHIVE_DIGEST \
    SPDX_FILE SPDX_SHA CDX_FILE CDX_SHA PROV_FILE PROV_SHA < <(
    python3 -I - "$manifest_path" <<'PY'
import json
import sys

m = json.load(open(sys.argv[1], encoding="utf-8"))
oci = m.get("oci") or {}
digest = oci.get("archive_manifest_digest") or ""
if not digest.startswith("sha256:") or len(digest) != 71:
    print("error: manifest declares no oci.archive_manifest_digest; the registry "
          "digest cannot be bound to the signed manifest", file=sys.stderr)
    raise SystemExit(1)
for label, ref in (("sbom.oci_spdx", (m.get("sbom") or {}).get("oci_spdx")),
                   ("sbom.oci_cyclonedx", (m.get("sbom") or {}).get("oci_cyclonedx")),
                   ("provenance", m.get("provenance"))):
    if not ref or not ref.get("filename") or not ref.get("sha256"):
        print(f"error: manifest lacks {label} filename/sha256", file=sys.stderr)
        raise SystemExit(1)
print(" ".join([
    m["version"], m["arch"], m["commit"], oci["archive"], digest,
    m["sbom"]["oci_spdx"]["filename"], m["sbom"]["oci_spdx"]["sha256"],
    m["sbom"]["oci_cyclonedx"]["filename"], m["sbom"]["oci_cyclonedx"]["sha256"],
    m["provenance"]["filename"], m["provenance"]["sha256"],
]))
PY
  ) || exit 1

  if [ -n "$TAG" ]; then
    IMAGE_TAG="$TAG"
  elif [ "${#MANIFESTS[@]}" -eq 1 ]; then
    IMAGE_TAG="$VERSION"
  else
    IMAGE_TAG="${VERSION}-${ARCH}"
  fi

  for f in "$IMAGE_ARCHIVE" "$SPDX_FILE" "$CDX_FILE" "$PROV_FILE"; do
    [ -f "$DIST_DIR/$f" ] || { echo "error: manifest artifact missing in dist: $f" >&2; exit 1; }
  done
  # The attestation bytes must be the signed bytes; verify-release already
  # proved this from a clean copy, and this re-check keeps publish honest
  # even if the dist changed between the two steps in the same run.
  [ "$(sha256sum "$DIST_DIR/$SPDX_FILE" | cut -d' ' -f1)" = "$SPDX_SHA" ] \
    || { echo "error: $SPDX_FILE sha256 differs from the signed manifest" >&2; exit 1; }
  [ "$(sha256sum "$DIST_DIR/$CDX_FILE" | cut -d' ' -f1)" = "$CDX_SHA" ] \
    || { echo "error: $CDX_FILE sha256 differs from the signed manifest" >&2; exit 1; }
  [ "$(sha256sum "$DIST_DIR/$PROV_FILE" | cut -d' ' -f1)" = "$PROV_SHA" ] \
    || { echo "error: $PROV_FILE sha256 differs from the signed manifest" >&2; exit 1; }

  echo "==> publishing $ARCH image ${REPOSITORY}:${IMAGE_TAG} (expected digest $ARCHIVE_DIGEST)"

  # Version tags are immutable here: refuse to move a tag that already
  # points at different bytes. Fail-closed: only an explicit registry
  # "not found" (404) means the tag is free. Any other resolve error
  # (401/403, 5xx, network failure) aborts BEFORE anything is copied,
  # because reading it as "free" could silently move an existing tag.
  # oras surfaces a registry 404 on stderr as "...: not found" with
  # exit 1 (verified against registry:2 with oras 1.2.0; an
  # unreachable registry reads "connection refused" instead).
  # TOCTOU limit, accepted and documented: between this check and the
  # tag application another publisher could still move the tag, since
  # the registry offers no lock here. The post-copy re-check below
  # detects a moved tag after the fact; it cannot undo it.
  RESOLVE_OUTPUT=""
  if RESOLVE_OUTPUT="$(oras resolve "${ORAS_FLAGS[@]}" --no-tty "${REPOSITORY}:${IMAGE_TAG}" 2>&1)"; then
    EXISTING_DIGEST="$(printf '%s' "$RESOLVE_OUTPUT" | grep -Eo 'sha256:[0-9a-f]{64}' | head -n 1 || true)"
    if [ -z "$EXISTING_DIGEST" ]; then
      echo "error: oras resolve reported no digest for ${REPOSITORY}:${IMAGE_TAG}; refusing to publish (fail-closed)" >&2
      [ -n "$RESOLVE_OUTPUT" ] && printf '%s\n' "$RESOLVE_OUTPUT" >&2
      exit 1
    fi
  else
    case "$RESOLVE_OUTPUT" in
      *": not found"*|*"404 Not Found"*|*"MANIFEST_UNKNOWN"*|*"NAME_UNKNOWN"*|*"manifest unknown"*)
        EXISTING_DIGEST=""
        ;;
      *)
        echo "error: cannot check whether tag ${REPOSITORY}:${IMAGE_TAG} already exists; refusing to publish instead of risking moving it (fail-closed):" >&2
        [ -n "$RESOLVE_OUTPUT" ] && printf '%s\n' "$RESOLVE_OUTPUT" >&2
        exit 1
        ;;
    esac
  fi
  if [ -n "$EXISTING_DIGEST" ] && [ "$EXISTING_DIGEST" != "$ARCHIVE_DIGEST" ]; then
    echo "error: tag ${REPOSITORY}:${IMAGE_TAG} already exists at $EXISTING_DIGEST, expected $ARCHIVE_DIGEST: version tags are immutable, refusing to move it" >&2
    exit 1
  fi

  # Extract the OCI archive to a layout directory and push from there
  # with --preserve-digests: the registry manifest digest stays the
  # signed archive_manifest_digest instead of a re-serialized variant.
  LAYOUT_DIR="$(mktemp -d)"
  python3 -I - "$DIST_DIR/$IMAGE_ARCHIVE" "$LAYOUT_DIR" <<'PY' || { rm -rf "$LAYOUT_DIR"; exit 1; }
import sys
import tarfile

archive, dest = sys.argv[1], sys.argv[2]
with tarfile.open(archive) as tf:
    for member in tf.getmembers():
        parts = member.name.split("/")
        if member.name.startswith("/") or ".." in parts:
            print(f"error: unsafe path in OCI archive: {member.name}", file=sys.stderr)
            raise SystemExit(1)
    try:
        tf.extractall(dest, filter="data")
    except TypeError:
        tf.extractall(dest)
PY
  LAYOUT_REF="$(python3 -I - "$LAYOUT_DIR/index.json" "$ARCHIVE_DIGEST" <<'PY'
import json
import sys

index = json.load(open(sys.argv[1], encoding="utf-8"))
digest = sys.argv[2]
for entry in index.get("manifests", []):
    if entry.get("digest") == digest:
        name = (entry.get("annotations") or {}).get("org.opencontainers.image.ref.name", "")
        if name:
            print(name)
            raise SystemExit(0)
print("error: OCI layout index has no ref.name annotation for the signed digest", file=sys.stderr)
raise SystemExit(1)
PY
  )" || { rm -rf "$LAYOUT_DIR"; exit 1; }

  # Push under a throwaway tag named after the digest first: the
  # version tag does not exist yet, so a divergent digest after the
  # copy burns only the throwaway tag. The version tag is applied
  # last (below), after the digest check and the attestations.
  TMP_TAG="tmp-${ARCHIVE_DIGEST#sha256:}"
  skopeo copy --preserve-digests "${SKOPEO_DEST_FLAGS[@]}" \
    "oci:${LAYOUT_DIR}:${LAYOUT_REF}" \
    "docker://${REPOSITORY}:${TMP_TAG}" \
    >/dev/null
  rm -rf "$LAYOUT_DIR"

  REGISTRY_DIGEST="$(skopeo inspect "${SKOPEO_INSPECT_FLAGS[@]}" \
    --format '{{.Digest}}' "docker://${REPOSITORY}:${TMP_TAG}")"
  if [ "$REGISTRY_DIGEST" != "$ARCHIVE_DIGEST" ]; then
    echo "error: registry digest $REGISTRY_DIGEST does not match the signed archive_manifest_digest $ARCHIVE_DIGEST" >&2
    exit 1
  fi
  echo "    digest ok: ${REPOSITORY}@${REGISTRY_DIGEST}"

  # --- Attestations, referable by the subject digest -------------------------
  declare -A ATT_DIGESTS=()
  for entry in "${ATTESTATION_TYPES[@]}"; do
    IFS='|' read -r kind artifact_type layer_media_type <<<"$entry"
    case "$kind" in
      spdx) file="$SPDX_FILE"; sha="$SPDX_SHA" ;;
      cyclonedx) file="$CDX_FILE"; sha="$CDX_SHA" ;;
      provenance) file="$PROV_FILE"; sha="$PROV_SHA" ;;
    esac
    case "$file" in
      */*) echo "error: manifest artifact is not a dist basename: $file" >&2; exit 1 ;;
    esac
    # oras rejects absolute layer paths; attach from inside dist/ with the
    # basename the manifest declares (the blob bytes are identical).
    out="$(cd "$DIST_DIR" && oras attach --distribution-spec "$DIST_SPEC" \
      --artifact-type "$artifact_type" \
      "${ORAS_FLAGS[@]}" --no-tty \
      -a "org.opencontainers.image.revision=${COMMIT}" \
      -a "hodei.version=${VERSION}" \
      -a "hodei.arch=${ARCH}" \
      "${REPOSITORY}@${REGISTRY_DIGEST}" \
      "${file}:${layer_media_type}")"
    att_digest="$(printf '%s\n' "$out" | sed -n 's/^Digest: //p' | head -n 1)"
    [ -n "$att_digest" ] || att_digest="$(printf '%s\n' "$out" | grep -Eo 'sha256:[0-9a-f]{64}' | head -n 1 || true)"
    [ -n "$att_digest" ] || { echo "error: oras attach did not report a digest for $kind attestation" >&2; exit 1; }
    ATT_DIGESTS["$kind"]="$att_digest"
    echo "    attestation $kind: ${REPOSITORY}@${att_digest} (file sha256 $sha)"
  done

  # Apply the version tag last, from the verified digest, and
  # re-resolve it: the tag must point at the signed digest. A tag
  # moved by another publisher in the TOCTOU window is detected
  # here after the fact (see the header: accepted limit).
  skopeo copy --preserve-digests "${SKOPEO_SRC_FLAGS[@]}" "${SKOPEO_DEST_FLAGS[@]}" \
    "docker://${REPOSITORY}@${REGISTRY_DIGEST}" \
    "docker://${REPOSITORY}:${IMAGE_TAG}" \
    >/dev/null
  TAG_OUTPUT="$(oras resolve "${ORAS_FLAGS[@]}" --no-tty "${REPOSITORY}:${IMAGE_TAG}" 2>&1)" || {
    echo "error: cannot re-resolve tag ${REPOSITORY}:${IMAGE_TAG} after applying it: $TAG_OUTPUT" >&2
    exit 1
  }
  TAG_DIGEST="$(printf '%s' "$TAG_OUTPUT" | grep -Eo 'sha256:[0-9a-f]{64}' | head -n 1 || true)"
  if [ "$TAG_DIGEST" != "$ARCHIVE_DIGEST" ]; then
    echo "error: tag ${REPOSITORY}:${IMAGE_TAG} resolves to ${TAG_DIGEST:-nothing}, expected $ARCHIVE_DIGEST" >&2
    exit 1
  fi
  echo "    tag ok: ${REPOSITORY}:${IMAGE_TAG} -> ${TAG_DIGEST}"

  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
    "$ARCH" "$VERSION" "$COMMIT" "$IMAGE_TAG" "$REGISTRY_DIGEST" \
    "$SPDX_FILE" "$SPDX_SHA" "$CDX_FILE" "$CDX_SHA" \
    "$PROV_FILE" "$PROV_SHA" >>"$PUBLISHED_TSV"
  printf 'attestation\t%s\t%s\n' "spdx" "${ATT_DIGESTS[spdx]}" >>"$PUBLISHED_TSV"
  printf 'attestation\t%s\t%s\n' "cyclonedx" "${ATT_DIGESTS[cyclonedx]}" >>"$PUBLISHED_TSV"
  printf 'attestation\t%s\t%s\n' "provenance" "${ATT_DIGESTS[provenance]}" >>"$PUBLISHED_TSV"
done

# --- 3. Operator receipt -------------------------------------------------------

python3 -I - "$PUBLISHED_TSV" "$DIST_DIR/publication.json" "$REPOSITORY" \
  "$DIST_SPEC" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" <<'PY'
import json
import sys

tsv_path, out_path, repository, spec, published_at = sys.argv[1:6]
images = []
current = None
for line in open(tsv_path, encoding="utf-8"):
    parts = line.rstrip("\n").split("\t")
    if parts[0] == "attestation":
        kind, digest = parts[1], parts[2]
        current["attestations"][kind] = {"manifest_digest": digest}
        continue
    (arch, version, commit, tag, digest,
     spdx_file, spdx_sha, cdx_file, cdx_sha, prov_file, prov_sha) = parts[:11]
    current = {
        "arch": arch,
        "version": version,
        "commit": commit,
        "tag": tag,
        "digest": digest,
        "reference": f"{repository}@{digest}",
        "files": {
            "spdx": {"filename": spdx_file, "sha256": spdx_sha},
            "cyclonedx": {"filename": cdx_file, "sha256": cdx_sha},
            "provenance": {"filename": prov_file, "sha256": prov_sha},
        },
        "attestations": {},
    }
    images.append(current)

doc = {
    "schema": "hodei-publication/v1",
    "repository": repository,
    "distribution_spec": spec,
    "published_at": published_at,
    "images": images,
    "honest_limits": (
        "publication.json is NOT signed and is NOT part of SHA256SUMS; "
        "the signed *.manifest.json in the same dist directory is the trust "
        "anchor. Re-verify with scripts/verify-release.sh --registry "
        "<reference> <dist-directory>."
    ),
}
with open(out_path, "w", encoding="utf-8") as f:
    json.dump(doc, f, indent=2)
    f.write("\n")
print(f"publication receipt: {out_path} (unsigned operator receipt, not in SHA256SUMS)")
for img in images:
    print(f"  {img['reference']}  (tag :{img['tag']})")
PY
