#!/usr/bin/env bash
# Builds the reproducible OCI container image, SBOMs (SPDX/CycloneDX),
# dependency/license matrix, build provenance attestation, and OpenPGP
# signatures anchored by a single release manifest.json.
#
# Produces in <output-directory> (default: ./dist):
#   hodei-artifacts-api-<version>-<target>.tar.gz
#   hodei-artifacts-api-<version>-<target>.tar.gz.sha256
#   hodei-artifacts-api-<version>-<arch>-oci.tar
#   hodei-artifacts-api-<version>-<arch>-oci.tar.sha256
#   hodei-artifacts-api-<version>-<arch>-oci.digest
#   hodei-artifacts-api-<version>-<arch>-oci.spdx.json
#   hodei-artifacts-api-<version>-<arch>-oci.cdx.json
#   hodei-artifacts-api-<version>-<arch>-cargo.spdx.json
#   hodei-artifacts-api-<version>-<arch>-licenses.json
#   hodei-artifacts-api-<version>-<arch>.provenance.json
#   hodei-artifacts-api-<version>-<arch>.manifest.json
#   hodei-artifacts-api-<version>-<arch>.manifest.json.asc
#   release-signing-key.asc
#   SHA256SUMS
#   SHA256SUMS.asc
#   hodei-artifacts-api-<version>-<arch>.conformance.json
#                                 (only when the tree recorded receipts of
#     THIS build: the ObservationReport of the conformance runs this tree
#     executed, one document at the root of the bundle, linked from the
#     signed manifest; the absence is an explicitly not-verified report,
#     never a build failure)
#
# Cross-architecture (HSP-287): `HODEI_OCI_ARCH=aarch64` builds the arm64
# binary with cargo-zigbuild, the arm64 tarball and the `linux/arm64` image
# (the base image is pulled for that platform; running it on an x86_64 host
# needs a qemu-user binfmt handler). The image is tagged
# `localhost/hodei-artifacts-api:<version>-aarch64` and `:latest` is never
# moved off the host architecture. Files are named with that architecture, so
# both architectures can share one output directory (scripts/release-bundle.sh
# regenerates the shared SHA256SUMS and signs it).
#
# Usage: scripts/package-oci.sh [output-directory]

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="${1:-$ROOT/dist}"
BIN_NAME="hodei-artifacts-api"

cd "$ROOT"

VERSION="$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)"
if [ -z "$VERSION" ]; then
  echo "error: could not read version from Cargo.toml" >&2
  exit 1
fi

HOST_ARCH="$(uname -m)"
ARCH="${HODEI_OCI_ARCH:-$HOST_ARCH}"
case "$ARCH" in
  x86_64) OCI_PLATFORM="linux/amd64" ;;
  aarch64) OCI_PLATFORM="linux/arm64" ;;
  *) echo "error: unsupported HODEI_OCI_ARCH: $ARCH (x86_64 or aarch64)" >&2; exit 1 ;;
esac

# shellcheck source=scripts/lib-release-tree.sh
. "$ROOT/scripts/lib-release-tree.sh"
TREE_CLEAN="$(release_require_clean_tree "$ROOT" "$OUT_DIR")" || exit 1

# The architecture, the Rust target and the image platform must be one and the
# same: a stray OCI_RUST_TARGET must not label an aarch64 binary as x86_64.
ZIG_TARGET="${OCI_RUST_TARGET:-${ARCH}-unknown-linux-gnu.2.36}"
RUST_TRIPLE="${ZIG_TARGET%%.*}"
if [ "${RUST_TRIPLE%%-*}" != "$ARCH" ]; then
  echo "error: OCI_RUST_TARGET ($ZIG_TARGET) targets ${RUST_TRIPLE%%-*} but the release architecture is $ARCH" >&2
  exit 1
fi

COMMIT="$(git rev-parse HEAD 2>/dev/null || echo unknown)"
SHORT_COMMIT="$(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct 2>/dev/null || echo 0)}"
BUILD_DATE="$(date -u -d "@${SOURCE_DATE_EPOCH}" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || date -u +%Y-%m-%dT%H:%M:%SZ)"

TARGET_DIR="$(cargo metadata --no-deps --format-version 1 | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p' | head -n 1)"
if [ -z "$TARGET_DIR" ]; then
  echo "error: could not read cargo target_directory" >&2
  exit 1
fi

PODMAN_STORAGE_DRIVER="${PODMAN_STORAGE_DRIVER:-vfs}"
PODMAN_ROOT="${PODMAN_ROOT:-/var/tmp/podman-root}"
PODMAN_RUNROOT="${PODMAN_RUNROOT:-/var/tmp/podman-runroot}"
PODMAN_CMD=(podman --storage-driver="$PODMAN_STORAGE_DRIVER" --root "$PODMAN_ROOT" --runroot "$PODMAN_RUNROOT")

run_syft() {
  if command -v syft >/dev/null 2>&1; then
    syft "$@"
  elif command -v mise >/dev/null 2>&1; then
    mise exec syft@latest -- syft "$@"
  else
    echo "error: syft not found in PATH and mise is unavailable" >&2
    exit 1
  fi
}

# Build portable Linux binary targeting Debian Bookworm glibc (2.36) with
# vendored OpenSSL so the runtime image needs no host-specific libssl.so.4.
# Only the production API binary is built and staged for the OCI image
# (the legacy operator binaries were retired in HSP-314 F4).
if [ "$ARCH" != "$HOST_ARCH" ] && ! command -v cargo-zigbuild >/dev/null 2>&1; then
  echo "error: building $ARCH on a $HOST_ARCH host needs cargo-zigbuild" >&2
  exit 1
fi

if command -v cargo-zigbuild >/dev/null 2>&1; then
  echo "==> building portable release binary with cargo-zigbuild ($ZIG_TARGET)"
  cargo zigbuild --release --target "$ZIG_TARGET" --no-default-features --features vendored-openssl --bin "$BIN_NAME"
  BIN_DIR="${TARGET_DIR}/${RUST_TRIPLE}/release"
  BUILD_RUST_TARGET="$ZIG_TARGET"
else
  echo "==> building release binary with cargo build"
  cargo build --release --no-default-features --features vendored-openssl --bin "$BIN_NAME"
  BIN_DIR="${TARGET_DIR}/release"
  BUILD_RUST_TARGET="$(rustc -vV | sed -n 's/^host: //p')"
fi

if [ ! -x "$BIN_DIR/$BIN_NAME" ]; then
  echo "error: expected binary missing: $BIN_DIR/$BIN_NAME" >&2
  exit 1
fi

# Ensure the release tarball is also present in OUT_DIR for correlation.
if [ "$ARCH" = "$HOST_ARCH" ]; then
  HOST_TRIPLE="$(rustc -vV | sed -n 's/^host: //p')"
  PACKAGE_TARGET_ENV=""
else
  HOST_TRIPLE="${RUST_TRIPLE}"
  PACKAGE_TARGET_ENV="$ZIG_TARGET"
fi
TARBALL_NAME="${BIN_NAME}-${VERSION}-${HOST_TRIPLE}.tar.gz"
if [ ! -f "$OUT_DIR/$TARBALL_NAME" ] || [ ! -f "$OUT_DIR/${TARBALL_NAME}.sha256" ]; then
  echo "==> building release tarball via scripts/package-release.sh ($HOST_TRIPLE)"
  SOURCE_DATE_EPOCH="$SOURCE_DATE_EPOCH" HODEI_PACKAGE_TARGET="$PACKAGE_TARGET_ENV" \
    "$ROOT/scripts/package-release.sh" "$OUT_DIR"
fi

# Stage deterministic OCI build context containing ONLY hodei-artifacts-api + configs.
OCI_STAGE="$OUT_DIR/oci-stage"
rm -rf "$OCI_STAGE"
mkdir -p "$OCI_STAGE/bin" "$OCI_STAGE/config"

install -m 0755 "$BIN_DIR/$BIN_NAME" "$OCI_STAGE/bin/$BIN_NAME"
OCI_BIN_SHA256="$(sha256sum "$OCI_STAGE/bin/$BIN_NAME" | cut -d' ' -f1)"

for cfg in default.toml release.toml dgraph.toml; do
  if [ ! -f "$ROOT/config/$cfg" ]; then
    echo "error: missing config/$cfg" >&2
    exit 1
  fi
  install -m 0644 "$ROOT/config/$cfg" "$OCI_STAGE/config/$cfg"
done

# The console travels with the API.
#
# The image is the way a deployment installs the service, and a deployment
# that installs the service expects the interface of the service too. The
# build is made here, from the sources of the same commit, and the image
# declares where it is, so the service serves it without being told.
echo "==> building the console"
"$ROOT/scripts/build-console.sh" "$OCI_STAGE/web" "$VERSION"

find "$OCI_STAGE" -exec touch -h -d "@${SOURCE_DATE_EPOCH}" {} +

if [ "$ARCH" = "$HOST_ARCH" ]; then
  IMAGE_TAG="localhost/hodei-artifacts-api:${VERSION}"
  TAG_ARGS=(-t "$IMAGE_TAG" -t "localhost/hodei-artifacts-api:latest")
else
  IMAGE_TAG="localhost/hodei-artifacts-api:${VERSION}-${ARCH}"
  TAG_ARGS=(-t "$IMAGE_TAG")
fi

echo "==> building OCI image $IMAGE_TAG ($OCI_PLATFORM)"
# The revision the image carries (OCI label and, through the Containerfile,
# the default of HODEI_DEPLOYMENT_COMMIT) is the FULL commit, not its short
# form: the conformance receipts stamp builds with the exact SHA the tree
# runs, and the verifier compares builds exactly. A short SHA in the label
# would never line up with a receipt, and a receipt that never lines up is
# a deployment that verifies nothing.
"${PODMAN_CMD[@]}" build \
  --platform "$OCI_PLATFORM" \
  --format oci \
  --timestamp "$SOURCE_DATE_EPOCH" \
  --build-arg "VERSION=$VERSION" \
  --build-arg "VCS_REF=$COMMIT" \
  --build-arg "BUILD_DATE=$BUILD_DATE" \
  -f "$ROOT/Containerfile" \
  "${TAG_ARGS[@]}" \
  "$OCI_STAGE"

PREFIX="${BIN_NAME}-${VERSION}-${ARCH}"
OCI_ARCHIVE_NAME="${PREFIX}-oci.tar"
OCI_ARCHIVE="$OUT_DIR/$OCI_ARCHIVE_NAME"
OCI_DIGEST_FILE="$OUT_DIR/${PREFIX}-oci.digest"
OCI_SPDX_NAME="${PREFIX}-oci.spdx.json"
OCI_SPDX_FILE="$OUT_DIR/$OCI_SPDX_NAME"
OCI_CDX_NAME="${PREFIX}-oci.cdx.json"
OCI_CDX_FILE="$OUT_DIR/$OCI_CDX_NAME"
CARGO_SPDX_NAME="${PREFIX}-cargo.spdx.json"
CARGO_SPDX_FILE="$OUT_DIR/$CARGO_SPDX_NAME"
LICENSE_MATRIX_NAME="${PREFIX}-licenses.json"
LICENSE_MATRIX_FILE="$OUT_DIR/$LICENSE_MATRIX_NAME"
PROVENANCE_NAME="${PREFIX}.provenance.json"
PROVENANCE_FILE="$OUT_DIR/$PROVENANCE_NAME"
MANIFEST_NAME="${PREFIX}.manifest.json"
MANIFEST_FILE="$OUT_DIR/$MANIFEST_NAME"
SIGNING_KEY_NAME="release-signing-key.asc"
SIGNING_KEY_FILE="$OUT_DIR/$SIGNING_KEY_NAME"

rm -f \
  "$OCI_ARCHIVE" "$OCI_ARCHIVE.sha256" "$OCI_DIGEST_FILE" \
  "$OCI_SPDX_FILE" "$OCI_CDX_FILE" "$CARGO_SPDX_FILE" \
  "$LICENSE_MATRIX_FILE" "$PROVENANCE_FILE" \
  "$MANIFEST_FILE" "${MANIFEST_FILE}.asc" \
  "$SIGNING_KEY_FILE" "$OUT_DIR/SHA256SUMS" "$OUT_DIR/SHA256SUMS.asc"

echo "==> exporting OCI archive $OCI_ARCHIVE"
"${PODMAN_CMD[@]}" save --format oci-archive -o "$OCI_ARCHIVE" "$IMAGE_TAG"

IMAGE_DIGEST="$("${PODMAN_CMD[@]}" inspect --format '{{.Digest}}' "$IMAGE_TAG")"

# The digest of the image manifest INSIDE the archive (what a registry sees when
# the archive is pushed) and the architecture of its config. `podman inspect`
# reports the digest of the locally stored manifest, which can differ from the
# exported one, so both are recorded and verified separately.
read -r ARCHIVE_MANIFEST_DIGEST ARCHIVE_CONFIG_ARCH < <(python3 -I - "$OCI_ARCHIVE" <<'PY'
import json
import sys
import tarfile

with tarfile.open(sys.argv[1]) as tf:
    index = json.load(tf.extractfile("index.json"))
    if len(index["manifests"]) != 1:
        raise SystemExit("the OCI archive must hold exactly one image manifest")
    digest = index["manifests"][0]["digest"]
    manifest = json.load(tf.extractfile("blobs/sha256/" + digest.split(":", 1)[1]))
    config = json.load(tf.extractfile("blobs/sha256/" + manifest["config"]["digest"].split(":", 1)[1]))
print(digest, config["architecture"])
PY
)
[ -n "$ARCHIVE_MANIFEST_DIGEST" ] || { echo "error: could not read the archive manifest digest" >&2; exit 1; }
printf '%s\n' "$IMAGE_DIGEST" > "$OCI_DIGEST_FILE"

(
  cd "$OUT_DIR"
  sha256sum "$OCI_ARCHIVE_NAME" > "${OCI_ARCHIVE_NAME}.sha256"
)

echo "==> generating SPDX & CycloneDX SBOMs via syft"
run_syft scan "oci-archive:$OCI_ARCHIVE" -q -o "spdx-json=$OCI_SPDX_FILE"
run_syft scan "oci-archive:$OCI_ARCHIVE" -q -o "cyclonedx-json=$OCI_CDX_FILE"
run_syft scan "file:$ROOT/Cargo.lock" -q -o "spdx-json=$CARGO_SPDX_FILE"

echo "==> generating dependency & license matrix from cargo metadata"
CARGO_LOCK_SHA256="$(sha256sum "$ROOT/Cargo.lock" | cut -d' ' -f1)"
CARGO_METADATA_TMP="$OUT_DIR/.cargo-metadata.json"
cargo metadata --locked --format-version 1 > "$CARGO_METADATA_TMP"
# The policy (scripts/release-license-policy.json) fails the release on any
# UNKNOWN licence or one outside the allowlist; the same script re-checks the
# matrix in scripts/verify-release.sh.
python3 -I "$ROOT/scripts/release-license-matrix.py" generate \
  --metadata "$CARGO_METADATA_TMP" --out "$LICENSE_MATRIX_FILE" \
  --policy "$ROOT/scripts/release-license-policy.json" --root-package "$BIN_NAME" \
  --oci-cdx "$OCI_CDX_FILE"
rm -f "$CARGO_METADATA_TMP"

TARBALL_SHA256="$(cut -d' ' -f1 < "$OUT_DIR/${TARBALL_NAME}.sha256")"
OCI_ARCHIVE_SHA256="$(cut -d' ' -f1 < "$OUT_DIR/${OCI_ARCHIVE_NAME}.sha256")"
OCI_SPDX_SHA256="$(sha256sum "$OCI_SPDX_FILE" | cut -d' ' -f1)"
OCI_CDX_SHA256="$(sha256sum "$OCI_CDX_FILE" | cut -d' ' -f1)"
CARGO_SPDX_SHA256="$(sha256sum "$CARGO_SPDX_FILE" | cut -d' ' -f1)"
LICENSE_MATRIX_SHA256="$(sha256sum "$LICENSE_MATRIX_FILE" | cut -d' ' -f1)"

echo "==> generating build provenance attestation"
python3 - "$PROVENANCE_FILE" <<PY
import json
import sys

provenance = {
    "_type": "https://in-toto.io/Statement/v1",
    "subject": [
        {"name": "${TARBALL_NAME}", "digest": {"sha256": "${TARBALL_SHA256}"}},
        {"name": "${OCI_ARCHIVE_NAME}", "digest": {"sha256": "${OCI_ARCHIVE_SHA256}"}},
        {"name": "oci-binary:${BIN_NAME}", "digest": {"sha256": "${OCI_BIN_SHA256}"}},
        {"name": "${OCI_SPDX_NAME}", "digest": {"sha256": "${OCI_SPDX_SHA256}"}},
        {"name": "${OCI_CDX_NAME}", "digest": {"sha256": "${OCI_CDX_SHA256}"}},
        {"name": "${CARGO_SPDX_NAME}", "digest": {"sha256": "${CARGO_SPDX_SHA256}"}},
        {"name": "${LICENSE_MATRIX_NAME}", "digest": {"sha256": "${LICENSE_MATRIX_SHA256}"}},
    ],
    "predicateType": "https://slsa.dev/provenance/v1",
    "predicate": {
        "buildDefinition": {
            "buildType": "https://hodei.local/release/oci-and-tarball/v1",
            "externalParameters": {
                "version": "${VERSION}",
                "commit": "${COMMIT}",
                "arch": "${ARCH}",
                "source_date_epoch": int("${SOURCE_DATE_EPOCH}"),
                "rust_target": "${BUILD_RUST_TARGET}",
                "tree_clean": "${TREE_CLEAN}" == "true",
                "oci_image_digest": "${IMAGE_DIGEST}",
            },
            "resolvedDependencies": [
                {
                    "uri": "git+local@commit/${COMMIT}",
                    "digest": {"gitCommit": "${COMMIT}"},
                },
                {
                    "uri": "file:Cargo.lock",
                    "digest": {"sha256": "${CARGO_LOCK_SHA256}"},
                },
            ],
        },
        "runDetails": {
            "builder": {
                "id": "https://hodei.local/builders/local-workstation/v1",
            },
            "metadata": {
                "startedOn": "${BUILD_DATE}",
                "finishedOn": "${BUILD_DATE}",
                "honest_limits": (
                    "Local reproducible build attestation without hosted/isolated builder "
                    "non-falsifiability; does not claim SLSA Build Level 2 or higher."
                ),
            },
        },
    },
}

with open(sys.argv[1], "w", encoding="utf-8") as f:
    json.dump(provenance, f, indent=2)
    f.write("\n")
PY
PROVENANCE_SHA256="$(sha256sum "$PROVENANCE_FILE" | cut -d' ' -f1)"

# The conformance receipts the tree recorded, when it recorded any: each
# receipt is an ObservationReport naming the build it ran on, the client
# version that ran it and the route it exercised. They travel with the
# release as ONE report at the root of the bundle, hashed and signed like
# everything else, so a published build can carry the report of its own
# execution. The root is not a whim: the verifier refuses any SHA256SUMS
# path that carries a `/`, so sidecar files in a subdirectory could never
# survive their own verifier (HSP-396 F07). The report carries only the
# observations of THIS build: a receipt stamped with another commit stays
# out of the report, and the build log says so. No receipts of this build
# is NOT an error and NOT a silent lie: the manifest records the absence
# explicitly (`"report": null`), the verifier says the release ships
# without a report, and the absence is never turned into a blocker. Two
# receipts that observe the same case contradict each other: the merge
# refuses, and a contradictory report packages nothing.
RECEIPTS_SOURCE="$TARGET_DIR/uat/hsp111-npm-receipts"
CONFORMANCE_REPORT_NAME="${PREFIX}.conformance.json"
CONFORMANCE_REPORT_FILE="$OUT_DIR/$CONFORMANCE_REPORT_NAME"
rm -f "$CONFORMANCE_REPORT_FILE"
CONFORMANCE_REPORT_SHA256=""
CONFORMANCE_REPORT_COUNT=0
if compgen -G "$RECEIPTS_SOURCE/*.json" > /dev/null; then
  echo "==> merging the conformance receipts of this build into $CONFORMANCE_REPORT_NAME"
  MERGE_STATUS=0
  python3 -I - "$CONFORMANCE_REPORT_FILE" "$COMMIT" "$RECEIPTS_SOURCE"/*.json <<'PY' || MERGE_STATUS=$?
import json
import sys

out_path, release_commit, *receipt_paths = sys.argv[1:]
observations = []
seen = set()
for path in sorted(receipt_paths):
    with open(path, encoding="utf-8") as handle:
        try:
            report = json.load(handle)
        except json.JSONDecodeError as error:
            print(f"error: receipt {path} does not parse: {error}", file=sys.stderr)
            raise SystemExit(1)
    commit = report.get("commit")
    if not isinstance(commit, str) or not commit.strip():
        print(
            f"error: receipt {path} carries no build commit: it says nothing "
            "about whose run it is",
            file=sys.stderr,
        )
        raise SystemExit(1)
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
            raise SystemExit(1)
        reference = f"{suite}::{case}"
        # The rule is per OBSERVATION, not per envelope: a receipt whose
        # envelope names this build can still carry an observation of
        # another build (a stale or tampered receipt in a directory that
        # is not cleaned between builds), and the verifier refuses any
        # observation whose commit is not the release commit. Filtering
        # the envelope alone would package a bundle its own verifier
        # kills, so the same rule is applied here, observation by
        # observation (P2 of the goldfish review of HSP-396).
        observation_commit = observation.get("commit")
        if observation_commit != release_commit:
            print(
                f"observation excluded (other build): `{reference}` of "
                f"{path} claims build {observation_commit}"
            )
            continue
        if reference in seen:
            print(
                f"error: two receipts observe `{reference}`: one case, one "
                "run; a contradictory report packages nothing",
                file=sys.stderr,
            )
            raise SystemExit(1)
        seen.add(reference)
        observations.append(observation)

if not observations:
    raise SystemExit(3)

with open(out_path, "w", encoding="utf-8") as handle:
    json.dump(
        {"commit": release_commit, "observations": observations},
        handle,
        indent=2,
        sort_keys=True,
    )
    handle.write("\n")
PY
  if [ "$MERGE_STATUS" -eq 0 ]; then
    CONFORMANCE_REPORT_SHA256="$(sha256sum "$CONFORMANCE_REPORT_FILE" | cut -d' ' -f1)"
    CONFORMANCE_REPORT_COUNT="$(python3 -I -c 'import json,sys; print(len(json.load(open(sys.argv[1]))["observations"]))' "$CONFORMANCE_REPORT_FILE")"
    echo "conformance report: $CONFORMANCE_REPORT_FILE ($CONFORMANCE_REPORT_COUNT observation(s) of build ${COMMIT:0:12})"
  elif [ "$MERGE_STATUS" -eq 3 ]; then
    echo "==> every receipt belongs to another build: the release ships without a report, and says so"
  else
    exit 1
  fi
else
  echo "==> no conformance receipts recorded in this tree: the release ships without a report, and says so"
fi

if [ -n "$CONFORMANCE_REPORT_SHA256" ]; then
  CONFORMANCE_MANIFEST_JSON="\"report\": {
    \"filename\": \"${CONFORMANCE_REPORT_NAME}\",
    \"sha256\": \"${CONFORMANCE_REPORT_SHA256}\"
  },
  \"observations\": ${CONFORMANCE_REPORT_COUNT}"
else
  CONFORMANCE_MANIFEST_JSON="\"report\": null"
fi

# --- OpenPGP Signing (zero static CI secrets) -------------------------------
EPHEMERAL_GPG_DIR=""
cleanup_gpg() {
  if [ -n "$EPHEMERAL_GPG_DIR" ] && [ -d "$EPHEMERAL_GPG_DIR" ]; then
    rm -rf "$EPHEMERAL_GPG_DIR"
  fi
}
trap cleanup_gpg EXIT

if [ -n "${RELEASE_GPG_HOME:-}" ] && [ -n "${RELEASE_GPG_KEY_ID:-}" ]; then
  GPG_HOME="$RELEASE_GPG_HOME"
  GPG_KEY_ID="$RELEASE_GPG_KEY_ID"
  # scripts/release-bundle.sh hands its own (possibly ephemeral) key over through
  # RELEASE_GPG_*; it declares the real origin of that key so the manifest never
  # claims an operator keyring for a throwaway key.
  case "${RELEASE_SIGNING_KEY_MODE:-operator-keyring}" in
    operator-keyring|ephemeral-local) SIGNING_KEY_MODE="${RELEASE_SIGNING_KEY_MODE:-operator-keyring}" ;;
    *) echo "error: unsupported RELEASE_SIGNING_KEY_MODE: ${RELEASE_SIGNING_KEY_MODE}" >&2; exit 1 ;;
  esac
else
  EPHEMERAL_GPG_DIR="$(mktemp -d)"
  GPG_HOME="$EPHEMERAL_GPG_DIR/gpghome"
  mkdir -p "$GPG_HOME"
  chmod 700 "$GPG_HOME"
  cat > "$EPHEMERAL_GPG_DIR/keyparams" <<EOF
Key-Type: eddsa
Key-Curve: ed25519
Key-Usage: sign
Name-Real: Hodei Release Ephemeral Signer
Name-Email: release-ephemeral@hodei.local
Expire-Date: 0
%no-protection
%commit
EOF
  GNUPGHOME="$GPG_HOME" gpg --batch --gen-key "$EPHEMERAL_GPG_DIR/keyparams" >/dev/null 2>&1
  GPG_KEY_ID="$(GNUPGHOME="$GPG_HOME" gpg --with-colons --list-secret-keys | awk -F: '/^fpr:/ {print $10; exit}')"
  SIGNING_KEY_MODE="ephemeral-local"
fi

GNUPGHOME="$GPG_HOME" gpg --armor --export "$GPG_KEY_ID" > "$SIGNING_KEY_FILE"
SIGNING_KEY_SHA256="$(sha256sum "$SIGNING_KEY_FILE" | cut -d' ' -f1)"

SURREALDB_IN_CARGO="$(python3 -c "import json; print('true' if json.load(open('$LICENSE_MATRIX_FILE'))['surrealdb_status']['present_in_cargo_toml'] else 'false')")"

cat > "$MANIFEST_FILE" <<EOF
{
  "name": "${BIN_NAME}",
  "version": "${VERSION}",
  "commit": "${COMMIT}",
  "arch": "${ARCH}",
  "tree_clean": ${TREE_CLEAN},
  "source_date_epoch": ${SOURCE_DATE_EPOCH},
  "build_date": "${BUILD_DATE}",
  "tarball": {
    "filename": "${TARBALL_NAME}",
    "sha256": "${TARBALL_SHA256}"
  },
  "oci": {
    "image": "${IMAGE_TAG}",
    "digest": "${IMAGE_DIGEST}",
    "archive_manifest_digest": "${ARCHIVE_MANIFEST_DIGEST}",
    "archive_config_arch": "${ARCHIVE_CONFIG_ARCH}",
    "platform": "${OCI_PLATFORM}",
    "archive": "${OCI_ARCHIVE_NAME}",
    "sha256": "${OCI_ARCHIVE_SHA256}",
    "binary_sha256": "${OCI_BIN_SHA256}",
    "legacy_migration_binaries_excluded": true,
    "surrealdb_in_cargo_toml": ${SURREALDB_IN_CARGO}
  },
  "sbom": {
    "oci_spdx": {
      "filename": "${OCI_SPDX_NAME}",
      "sha256": "${OCI_SPDX_SHA256}"
    },
    "oci_cyclonedx": {
      "filename": "${OCI_CDX_NAME}",
      "sha256": "${OCI_CDX_SHA256}"
    },
    "cargo_spdx": {
      "filename": "${CARGO_SPDX_NAME}",
      "sha256": "${CARGO_SPDX_SHA256}"
    }
  },
  "license_matrix": {
    "filename": "${LICENSE_MATRIX_NAME}",
    "sha256": "${LICENSE_MATRIX_SHA256}"
  },
  "provenance": {
    "filename": "${PROVENANCE_NAME}",
    "sha256": "${PROVENANCE_SHA256}"
  },
  "conformance": {
    ${CONFORMANCE_MANIFEST_JSON}
  },
  "signing": {
    "mechanism": "openpgp-detached",
    "key_mode": "${SIGNING_KEY_MODE}",
    "public_key": "${SIGNING_KEY_NAME}",
    "public_key_sha256": "${SIGNING_KEY_SHA256}",
    "fingerprint": "${GPG_KEY_ID}",
    "signed_files": [
      "SHA256SUMS",
      "${MANIFEST_NAME}"
    ],
    "honest_limits": "Ephemeral OpenPGP Ed25519 key generated per build without static CI secrets; verifies bundle integrity and post-build tamper resistance, not external PKI/Rekor identity."
  }
}
EOF

(
  cd "$OUT_DIR"
  sha256sum \
    "$TARBALL_NAME" \
    "$OCI_ARCHIVE_NAME" \
    "$(basename "$OCI_DIGEST_FILE")" \
    "$OCI_SPDX_NAME" \
    "$OCI_CDX_NAME" \
    "$CARGO_SPDX_NAME" \
    "$LICENSE_MATRIX_NAME" \
    "$PROVENANCE_NAME" \
    "$MANIFEST_NAME" \
    "$SIGNING_KEY_NAME" \
    > SHA256SUMS
)

if [ -n "$CONFORMANCE_REPORT_SHA256" ]; then
  (
    cd "$OUT_DIR"
    sha256sum "$CONFORMANCE_REPORT_NAME" >> SHA256SUMS
  )
fi

echo "==> signing SHA256SUMS and $MANIFEST_NAME with OpenPGP ($SIGNING_KEY_MODE)"
GNUPGHOME="$GPG_HOME" gpg --batch --yes --armor --detach-sign -u "$GPG_KEY_ID" -o "$OUT_DIR/SHA256SUMS.asc" "$OUT_DIR/SHA256SUMS"
GNUPGHOME="$GPG_HOME" gpg --batch --yes --armor --detach-sign -u "$GPG_KEY_ID" -o "${MANIFEST_FILE}.asc" "$MANIFEST_FILE"

echo
echo "oci-archive:    $OCI_ARCHIVE"
echo "oci-digest:     $IMAGE_DIGEST"
echo "sbom-oci-spdx:  $OCI_SPDX_FILE"
echo "sbom-oci-cdx:   $OCI_CDX_FILE"
echo "sbom-cargo:     $CARGO_SPDX_FILE"
echo "license-matrix: $LICENSE_MATRIX_FILE"
echo "provenance:     $PROVENANCE_FILE"
if [ -n "$CONFORMANCE_REPORT_SHA256" ]; then
  echo "conformance:    $CONFORMANCE_REPORT_FILE"
else
  echo "conformance:    (no report of this build recorded: the release ships explicitly not verified)"
fi
echo "manifest:       $MANIFEST_FILE"
echo "checksums:      $OUT_DIR/SHA256SUMS"
echo "signatures:     $OUT_DIR/SHA256SUMS.asc, ${MANIFEST_FILE}.asc"
