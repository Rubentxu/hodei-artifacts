#!/usr/bin/env bash
# Suite for scripts/publish-release.sh and the --registry mode of
# scripts/verify-release.sh (HSP-536, DIST-01).
#
# A loopback registry:2 (podman) is the real registry: the image and its
# SBOM/provenance attestations are pushed to it and read back by digest.
# The dist under test is built by a local builder that emits the same
# layout as scripts/package-oci.sh, including a real (minimal) OCI
# archive, so skopeo copies actual image bytes. Set
# HODEI_PUBLISH_E2E_DIST=<dist> to run the same publication/verification
# against a real dist produced by scripts/package-oci.sh (the builder's
# dists then serve only the negative cases). GHCR is never contacted:
# publishing there needs operator credentials and stays a documented
# manual step (charts/hodei-artifacts/README.md).
#
# Usage: scripts/test-publish-release.sh
# Environment:
#   HODEI_PUBLISH_E2E_DIST   dist built by package-oci.sh to publish
#   HODEI_PUBLISH_KEEP=1     keep the work directory on exit (debugging)

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PUBLISH="$ROOT/scripts/publish-release.sh"
VERIFY="$ROOT/scripts/verify-release.sh"

for tool in skopeo oras podman curl python3 gpg gpgv sha256sum; do
  command -v "$tool" >/dev/null 2>&1 || { echo "FAIL: $tool is required" >&2; exit 1; }
done

WORK="$(mktemp -d)"
REG_NAME="hodei-publish-test-$$"
cleanup() {
  podman rm -f "$REG_NAME" >/dev/null 2>&1 || true
  if [ "${HODEI_PUBLISH_KEEP:-0}" != "1" ]; then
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
not_run() { echo "NOT_RUN: $*"; }

VERSION="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$ROOT/Cargo.toml" | head -n 1)"
ARCH="$(uname -m)"
case "$ARCH" in
  x86_64) OCI_ARCH="amd64" ;;
  aarch64) OCI_ARCH="arm64" ;;
  *) fail "unsupported test arch $ARCH" ;;
esac
COMMIT="$(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)"
BIN="hodei-artifacts-api"
PREFIX="$BIN-$VERSION-$ARCH"

# --- dist builder (same layout as package-oci.sh, real OCI archive) ----------

cat > "$WORK/build-dist.py" <<'PY'
import hashlib
import io
import json
import os
import subprocess
import sys
import tarfile

(out, seed, root, version, arch, oci_arch, commit, gpg_home, key_id) = sys.argv[1:10]
os.makedirs(out, exist_ok=True)


def sha_bytes(b):
    return hashlib.sha256(b).hexdigest()


def sha_file(path):
    return sha_bytes(open(path, "rb").read())


def write(name, data):
    path = os.path.join(out, name)
    with open(path, "wb") as f:
        f.write(data if isinstance(data, bytes) else data.encode())
    return path


def ref(name):
    return {"filename": name, "sha256": sha_file(os.path.join(out, name))}


tarball = f"hodei-artifacts-api-{version}-{arch}-unknown-linux-gnu.tar.gz"
write(tarball, f"stub tarball {seed}\n")
write(tarball + ".sha256", f"{ref(tarball)['sha256']}  {tarball}\n")

# Minimal real OCI archive: one layer, one config, one manifest.
layer_buf = io.BytesIO()
with tarfile.open(fileobj=layer_buf, mode="w") as tf:
    data = f"stub binary {seed}\n".encode()
    info = tarfile.TarInfo("app/bin/hodei-artifacts-api")
    info.size, info.mtime, info.mode = len(data), 0, 0o755
    tf.addfile(info, io.BytesIO(data))
layer = layer_buf.getvalue()
config = {"architecture": oci_arch, "os": "linux", "created": "1970-01-01T00:00:00Z",
          "config": {}, "rootfs": {"type": "layers", "diff_ids": [f"sha256:{sha_bytes(layer)}"]}}
config_b = json.dumps(config, separators=(",", ":"), sort_keys=True).encode()
manifest_b = json.dumps({
    "schemaVersion": 2,
    "mediaType": "application/vnd.oci.image.manifest.v1+json",
    "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
               "digest": f"sha256:{sha_bytes(config_b)}", "size": len(config_b)},
    "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar",
                "digest": f"sha256:{sha_bytes(layer)}", "size": len(layer)}],
}, separators=(",", ":"), sort_keys=True).encode()
manifest_digest = f"sha256:{sha_bytes(manifest_b)}"
index = {"schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json",
         "manifests": [{"mediaType": "application/vnd.oci.image.manifest.v1+json",
                        "digest": manifest_digest, "size": len(manifest_b),
                        "platform": {"architecture": oci_arch, "os": "linux"},
                        "annotations": {"org.opencontainers.image.ref.name": f"{version}"}}]}
oci_archive = f"hodei-artifacts-api-{version}-{arch}-oci.tar"
with tarfile.open(os.path.join(out, oci_archive), "w") as tf:
    def add(name, data):
        info = tarfile.TarInfo(name)
        info.size, info.mtime, info.mode = len(data), 0, 0o644
        tf.addfile(info, io.BytesIO(data))
    add("oci-layout", b'{"imageLayoutVersion":"1.0.0"}')
    add("index.json", json.dumps(index).encode())
    for blob in (config_b, layer, manifest_b):
        add(f"blobs/sha256/{sha_bytes(blob)}", blob)
digest_name = oci_archive.removesuffix(".tar") + ".digest"
write(digest_name, manifest_digest + "\n")

spdx = f"hodei-artifacts-api-{version}-{arch}-oci.spdx.json"
cdx = f"hodei-artifacts-api-{version}-{arch}-oci.cdx.json"
cargo_spdx = f"hodei-artifacts-api-{version}-{arch}-cargo.spdx.json"
write(spdx, json.dumps({"spdxVersion": "SPDX-2.3", "packages": [{"name": seed}]}) + "\n")
write(cdx, json.dumps({"bomFormat": "CycloneDX", "components": [{"name": seed}]}) + "\n")
write(cargo_spdx, json.dumps({"spdxVersion": "SPDX-2.3", "packages": [{"name": "cargo"}]}) + "\n")

licenses = f"hodei-artifacts-api-{version}-{arch}-licenses.json"
subprocess.run([sys.executable, "-I", os.path.join(root, "scripts/release-license-matrix.py"),
                "generate", "--metadata",
                os.path.join(root, "tests/fixtures/release/cargo-metadata-min.json"),
                "--out", os.path.join(out, licenses), "--policy",
                os.path.join(root, "scripts/release-license-policy.json"),
                "--root-package", "hodei-artifacts-api",
                "--oci-cdx", os.path.join(out, cdx)], check=True)

prov_name = f"hodei-artifacts-api-{version}-{arch}.provenance.json"
subjects = [{"name": n, "digest": {"sha256": sha_file(os.path.join(out, n))}}
            for n in (tarball, oci_archive, spdx, cdx, cargo_spdx, licenses)]
provenance = {
    "_type": "https://in-toto.io/Statement/v1",
    "subject": subjects,
    "predicateType": "https://slsa.dev/provenance/v1",
    "predicate": {
        "buildDefinition": {"externalParameters": {
            "version": version, "commit": commit, "arch": arch,
            "rust_target": f"{arch}-unknown-linux-gnu.2.36", "tree_clean": True,
            "oci_image_digest": manifest_digest}},
        "runDetails": {"builder": {"id": "https://hodei.local/builders/local-workstation/v1"}},
    },
}
write(prov_name, json.dumps(provenance, indent=2) + "\n")

key_path = os.path.join(out, "release-signing-key.asc")
env = dict(os.environ, GNUPGHOME=gpg_home)
with open(key_path, "wb") as f:
    subprocess.run(["gpg", "--armor", "--export", key_id], stdout=f, env=env, check=True)

manifest_name = f"hodei-artifacts-api-{version}-{arch}.manifest.json"
doc = {
    "name": "hodei-artifacts-api", "version": version, "commit": commit, "arch": arch,
    "tree_clean": True, "source_date_epoch": 0, "build_date": "1970-01-01T00:00:00Z",
    "tarball": ref(tarball),
    "oci": {"image": "localhost/hodei-artifacts-api:test", "digest": manifest_digest,
            "archive_manifest_digest": manifest_digest, "archive_config_arch": oci_arch,
            "platform": f"linux/{oci_arch}", "archive": oci_archive,
            "sha256": sha_file(os.path.join(out, oci_archive)),
            "binary_sha256": sha_bytes(b"stub"), "legacy_migration_binaries_excluded": True,
            "surrealdb_in_cargo_toml": False},
    "sbom": {"oci_spdx": ref(spdx), "oci_cyclonedx": ref(cdx), "cargo_spdx": ref(cargo_spdx)},
    "license_matrix": ref(licenses),
    "provenance": ref(prov_name),
    "conformance": {"report": None},
    "signing": {"mechanism": "openpgp-detached", "key_mode": "ephemeral-local",
                "public_key": "release-signing-key.asc",
                "public_key_sha256": sha_file(key_path), "fingerprint": key_id,
                "signed_files": ["SHA256SUMS", manifest_name], "honest_limits": "stub"},
}
write(manifest_name, json.dumps(doc, indent=2) + "\n")

listed = [tarball, oci_archive, digest_name, spdx, cdx, cargo_spdx, licenses,
          prov_name, manifest_name, "release-signing-key.asc"]
with open(os.path.join(out, "SHA256SUMS"), "w", encoding="utf-8") as f:
    for name in listed:
        f.write(f"{sha_file(os.path.join(out, name))}  {name}\n")
for signed in ("SHA256SUMS", manifest_name):
    subprocess.run(["gpg", "--batch", "--yes", "--armor", "--detach-sign", "-u", key_id,
                    "-o", os.path.join(out, signed + ".asc"), os.path.join(out, signed)],
                   env=env, check=True, capture_output=True)
print(manifest_digest)
PY

# --- One ephemeral signing key for every builder dist -------------------------

export GNUPGHOME="$WORK/gpghome"
mkdir -p "$GNUPGHOME" && chmod 700 "$GNUPGHOME"
cat > "$WORK/keyparams" <<'KEY'
Key-Type: eddsa
Key-Curve: ed25519
Key-Usage: sign
Name-Real: Hodei Release Ephemeral Signer
Name-Email: release-ephemeral@hodei.local
Expire-Date: 0
%no-protection
%commit
KEY
gpg --batch --gen-key "$WORK/keyparams" >/dev/null 2>&1 \
  || fail "could not generate the ephemeral OpenPGP key"
KEY_ID="$(gpg --with-colons --list-secret-keys | awk -F: '/^fpr:/ {print $10; exit}')"
[ -n "$KEY_ID" ] || fail "no ephemeral key fingerprint"

build_dist() { # <dir> <seed> -> prints archive manifest digest
  python3 -I "$WORK/build-dist.py" "$1" "$2" "$ROOT" "$VERSION" "$ARCH" \
    "$OCI_ARCH" "$COMMIT" "$GNUPGHOME" "$KEY_ID"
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
REPO="127.0.0.1:${PORT}/hodei-artifacts-api"
ok "loopback registry:2 answering at $REPO"

# --- Main dist: builder dist, or a real package-oci dist -----------------------

if [ -n "${HODEI_PUBLISH_E2E_DIST:-}" ]; then
  DIST="$(cd "$HODEI_PUBLISH_E2E_DIST" && pwd)"
  DIGEST="$(python3 -I - "$DIST" <<'PY'
import glob
import json
import sys
paths = sorted(glob.glob(sys.argv[1] + "/*.manifest.json"))
assert len(paths) == 1, f"expected exactly one manifest, found {paths}"
print(json.load(open(paths[0], encoding="utf-8"))["oci"]["archive_manifest_digest"])
PY
  )" || fail "HODEI_PUBLISH_E2E_DIST does not hold exactly one signed manifest"
  not_run "stub dist builder skipped: publishing the real dist at $DIST"
else
  DIST="$WORK/dist-main"
  DIGEST="$(build_dist "$DIST" main)"
fi
REF="${REPO}@${DIGEST}"

# The local bundle still verifies exactly as before (no regression), and
# publishing an unverified dist is refused by construction (publish runs
# the same verification first).
"$VERIFY" "$DIST" >/dev/null 2>&1 || fail "local verify-release regressed on the dist under test"
ok "local verify-release passes on the dist (no regression)"

# --- Publish: image + attestations in one operation -----------------------------

"$PUBLISH" --registry "$REPO" --plain-http "$DIST" > "$WORK/publish.log" 2>&1 \
  || { cat "$WORK/publish.log" >&2; fail "publish-release.sh failed"; }
cat "$WORK/publish.log"

python3 -I - "$DIST/publication.json" "$DIGEST" "$VERSION" <<'PY' \
  || fail "publication.json does not record the signed digest/attestations"
import json
import sys
doc = json.load(open(sys.argv[1], encoding="utf-8"))
digest, version = sys.argv[2], sys.argv[3]
assert doc["schema"] == "hodei-publication/v1", doc.get("schema")
assert len(doc["images"]) == 1, doc["images"]
img = doc["images"][0]
assert img["digest"] == digest, (img["digest"], digest)
assert img["tag"] == version, img["tag"]
assert set(img["attestations"]) == {"spdx", "cyclonedx", "provenance"}, img["attestations"]
PY
ok "publication.json records digest $DIGEST with spdx/cyclonedx/provenance attestations"

REG_DIGEST="$(skopeo inspect --tls-verify=false --format '{{.Digest}}' \
  "docker://${REPO}:${VERSION}")"
[ "$REG_DIGEST" = "$DIGEST" ] \
  || fail "registry tag digest $REG_DIGEST != signed archive_manifest_digest $DIGEST"
ok "registry digest == signed oci.archive_manifest_digest"

DISCOVERED="$(oras discover --format json --distribution-spec v1.1-referrers-tag \
  --plain-http --no-tty "$REF" 2>/dev/null)"
for at in "application/vnd.hodei.sbom.spdx+json" \
          "application/vnd.hodei.sbom.cyclonedx+json" \
          "application/vnd.hodei.provenance.slsa+json"; do
  grep -qF "\"artifactType\": \"$at\"" <<<"$DISCOVERED" \
    || fail "oras discover does not list attestation $at for $REF"
done
ok "oras discover lists SPDX, CycloneDX and provenance referrers by digest"

# --- Verify against the registry -------------------------------------------------

"$VERIFY" --registry "$REF" --plain-http "$DIST" > "$WORK/verify-ok.log" 2>&1 \
  || { cat "$WORK/verify-ok.log" >&2; fail "verify-release --registry failed on the published digest"; }
grep -q "OK: registry $REF matches signed manifest" "$WORK/verify-ok.log" \
  || { cat "$WORK/verify-ok.log" >&2; fail "registry OK line missing"; }
grep -q "provenance builder:" "$WORK/verify-ok.log" \
  || fail "registry verification did not report the provenance builder"
cat "$WORK/verify-ok.log"
ok "verify-release --registry passes: registry == signed manifest by digest"

# --- Negative 1: another digest (correct attestations, wrong dist) ---------------

DIST2="$WORK/dist-other"
DIGEST2="$(build_dist "$DIST2" other)"
"$PUBLISH" --registry "$REPO" --tag other --plain-http "$DIST2" >/dev/null 2>&1 \
  || fail "publishing the second dist (setup for the cross-digest negative) failed"
if "$VERIFY" --registry "${REPO}@${DIGEST2}" --plain-http "$DIST" \
    > "$WORK/verify-cross.log" 2>&1; then
  fail "verify-release accepted another release's digest against this dist"
fi
grep -q "is not the oci.archive_manifest_digest of any signed manifest" "$WORK/verify-cross.log" \
  || { cat "$WORK/verify-cross.log" >&2; fail "cross-digest negative failed for the wrong reason"; }
ok "negative: another release's digest fails against this signed dist"

# --- Negative 2: manipulated attestation bytes in the registry -------------------

DIST3="$WORK/dist-bogus"
DIGEST3="$(build_dist "$DIST3" bogus)"
LAYOUT3="$WORK/layout-bogus"
mkdir -p "$LAYOUT3"
python3 -I - "$DIST3/$PREFIX-oci.tar" "$LAYOUT3" <<'PY' || fail "could not extract the bogus-case OCI archive"
import sys
import tarfile
with tarfile.open(sys.argv[1]) as tf:
    for m in tf.getmembers():
        assert not m.name.startswith("/") and ".." not in m.name.split("/"), m.name
    tf.extractall(sys.argv[2], filter="data")
PY
skopeo copy --preserve-digests --dest-tls-verify=false \
  "oci:${LAYOUT3}:${VERSION}" "docker://${REPO}:bogus" >/dev/null 2>&1 \
  || fail "could not push the bogus-case image (setup)"
printf '%s\n' '{"spdxVersion":"SPDX-2.3","packages":[{"name":"tampered"}]}' \
  > "$WORK/tampered.spdx.json"
( cd "$WORK" && oras attach --distribution-spec v1.1-referrers-tag \
    --artifact-type "application/vnd.hodei.sbom.spdx+json" \
    --plain-http --no-tty "${REPO}@${DIGEST3}" \
    "tampered.spdx.json:application/vnd.spdx+json" ) >/dev/null 2>&1 \
  || fail "could not attach the tampered SBOM (setup)"
if "$VERIFY" --registry "${REPO}@${DIGEST3}" --plain-http "$DIST3" \
    > "$WORK/verify-bogus.log" 2>&1; then
  fail "verify-release accepted a tampered SBOM attestation"
fi
grep -q "attestation bytes diverge from the signed manifest" "$WORK/verify-bogus.log" \
  || { cat "$WORK/verify-bogus.log" >&2; fail "tampered-attestation negative failed for the wrong reason"; }
ok "negative: tampered SBOM attestation bytes fail against the signed manifest"

# --- Negative 3: digest that exists in no manifest --------------------------------

ZERO_DIGEST="sha256:0000000000000000000000000000000000000000000000000000000000000000"
if "$VERIFY" --registry "${REPO}@${ZERO_DIGEST}" --plain-http "$DIST" \
    > "$WORK/verify-zero.log" 2>&1; then
  fail "verify-release accepted the all-zero digest"
fi
ok "negative: unknown digest fails"

# --- Negative 4: image published with no attestation attached ---------------------

DIST4="$WORK/dist-noatt"
DIGEST4="$(build_dist "$DIST4" noatt)"
LAYOUT4="$WORK/layout-noatt"
mkdir -p "$LAYOUT4"
python3 -I - "$DIST4/$PREFIX-oci.tar" "$LAYOUT4" <<'PY' || fail "could not extract the no-attestation OCI archive"
import sys
import tarfile
with tarfile.open(sys.argv[1]) as tf:
    for m in tf.getmembers():
        assert not m.name.startswith("/") and ".." not in m.name.split("/"), m.name
    tf.extractall(sys.argv[2], filter="data")
PY
skopeo copy --preserve-digests --dest-tls-verify=false \
  "oci:${LAYOUT4}:${VERSION}" "docker://${REPO}:noatt" >/dev/null 2>&1 \
  || fail "could not push the no-attestation image (setup)"
if "$VERIFY" --registry "${REPO}@${DIGEST4}" --plain-http "$DIST4" \
    > "$WORK/verify-noatt.log" 2>&1; then
  fail "verify-release accepted a digest with no attestation attached"
fi
grep -Eq 'no referrers discoverable|attestations are absent|missing .* attestation' "$WORK/verify-noatt.log" \
  || { cat "$WORK/verify-noatt.log" >&2; fail "missing-attestation negative failed for the wrong reason"; }
ok "negative: a digest with no attestation attached fails registry verification"

# --- Version tags are immutable -----------------------------------------------------

if "$PUBLISH" --registry "$REPO" --plain-http "$DIST2" > "$WORK/republish.log" 2>&1; then
  fail "publish-release moved an existing version tag to different bytes"
fi
grep -q "version tags are immutable" "$WORK/republish.log" \
  || { cat "$WORK/republish.log" >&2; fail "tag-immutability refusal had the wrong reason"; }
ok "negative: re-publishing different bytes under the version tag is refused"

# --- Negative 5: tag check fails closed on a resolve error (401-shaped) -------------

REAL_ORAS="$(command -v oras)" || fail "oras not found (setup)"
mkdir -p "$WORK/fakebin"
cat > "$WORK/fakebin/oras" <<EOF
#!/usr/bin/env bash
# Deterministic stand-in for a failing registry resolve: every other
# oras call delegates to the real binary. The reference is the last
# argument publish-release.sh passes to resolve.
if [ "\${1:-}" = "resolve" ]; then
  ref="\${@: -1}"
  echo "Error response from registry: failed to resolve digest: \${ref}: unauthorized" >&2
  exit 1
fi
exec "$REAL_ORAS" "\$@"
EOF
chmod +x "$WORK/fakebin/oras"
if PATH="$WORK/fakebin:$PATH" "$PUBLISH" --registry "$REPO" --plain-http "$DIST2" \
    > "$WORK/failclosed.log" 2>&1; then
  fail "publish-release treated a resolve error as a free tag and moved it"
fi
grep -q "fail-closed" "$WORK/failclosed.log" \
  || { cat "$WORK/failclosed.log" >&2; fail "fail-closed refusal had the wrong reason"; }
TAG_DIGEST_AFTER="$(skopeo inspect --tls-verify=false --format '{{.Digest}}' \
  "docker://${REPO}:${VERSION}")"
[ "$TAG_DIGEST_AFTER" = "$DIGEST" ] \
  || fail "tag moved despite the failed resolve: $TAG_DIGEST_AFTER != $DIGEST"
ok "negative: a resolve error (401-shaped) aborts before copying and the tag does not move"

echo
echo "PASS: $PASS checks (publish + registry verification + negatives)"

