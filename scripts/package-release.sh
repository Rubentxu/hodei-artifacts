#!/usr/bin/env bash
# Builds the release distribution of the `hodei-artifacts-api` binary.
#
# # What it produces
#
#   <out>/hodei-artifacts-api-<version>-<target>.tar.gz
#   <out>/hodei-artifacts-api-<version>-<target>.tar.gz.sha256
#
# The package carries the community quickstart with it: the tutorial, the
# script that executes it and the templates of the laboratory. Somebody who
# downloads the distribution can run it without a toolchain.
#
# # The console travels with the API
#
# The package carries the web console too, under `web/`. The console is
# the interface of the service, and a distribution that ships the API
# without it ships a server that nobody can look at. The service serves
# it when it is told where it is (`HODEI_CONSOLE__ROOT`), and the address
# of the API that the console calls is written into the document at
# runtime, so one console serves every deployment.
#
# # Why it is a script and not a shell history
#
# The release asset has to be regenerable from a commit: the same script, at
# the same commit, has to produce the same layout. Assembling the tarball by
# hand is how a distribution ends up shipping a file the program never reads.
#
# # The configuration file is not optional
#
# The service deserializes its configuration strictly and reads
# `config/default.toml` relative to the working directory. A distribution
# without that file does not start ("missing field `db_type`"), so the script
# refuses to build a package that does not contain it.
#
# # The build profile
#
# The profile is `release` unless `HODEI_PACKAGE_PROFILE=debug` is set. The
# debug profile exists so that the test suites can package the very layout
# of the distribution (this script, the same files) without paying for an
# optimized build. A debug package is never a release asset.
#
# # Cross-architecture packaging (HSP-287)
#
# `HODEI_PACKAGE_TARGET=<rust-triple>[.<glibc>]` (for example
# `aarch64-unknown-linux-gnu.2.36`) builds the same layout for another Linux
# architecture with `cargo zigbuild` and the vendored OpenSSL, and names the
# archive after that triple. Without it the host is packaged, as before.
#
# Usage: scripts/package-release.sh [output-directory]
# An existing stage or archive is never overwritten. Use a fresh output
# directory for another run; an interrupted run keeps its evidence.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="${1:-$ROOT/dist}"
BIN_NAME="hodei-artifacts-api"
# HSP-213: the release ships the service alone. The operator commands that
# read or indexed the embedded engine were retired in HSP-314 F4; the
# production binary and image must not contain SurrealDB nor RocksDB.

PROFILE="${HODEI_PACKAGE_PROFILE:-release}"
case "$PROFILE" in
  release) PROFILE_FLAGS=(--release) ;;
  debug) PROFILE_FLAGS=() ;;
  *)
    echo "error: HODEI_PACKAGE_PROFILE must be 'release' or 'debug', not '$PROFILE'" >&2
    exit 1
    ;;
esac

cd "$ROOT"

# --- Identity ---------------------------------------------------------------

VERSION="$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)"
if [ -z "$VERSION" ]; then
  echo "error: could not read the version from Cargo.toml" >&2
  exit 1
fi

CROSS_TARGET="${HODEI_PACKAGE_TARGET:-}"
if [ -n "$CROSS_TARGET" ]; then
  TARGET="${CROSS_TARGET%%.*}"
else
  TARGET="$(rustc -vV | sed -n 's/^host: //p')"
fi
if [ -z "$TARGET" ]; then
  echo "error: could not read the host target from rustc" >&2
  exit 1
fi

# The target directory is configured outside the repository on some hosts, so
# it is asked for instead of assumed.
TARGET_DIR="$(cargo metadata --no-deps --format-version 1 | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p' | head -n 1)"
if [ -z "$TARGET_DIR" ]; then
  echo "error: could not read the cargo target directory" >&2
  exit 1
fi

PKG_NAME="${BIN_NAME}-${VERSION}-${TARGET}"
STAGE="$OUT_DIR/stage/$PKG_NAME"
ARCHIVE="$OUT_DIR/${PKG_NAME}.tar.gz"

# --- Preflight --------------------------------------------------------------

CONFIG_FILE="config/default.toml"
if [ ! -f "$CONFIG_FILE" ]; then
  echo "error: $CONFIG_FILE is missing; the distribution would not boot" >&2
  exit 1
fi

for required in README.md LICENSE CHANGELOG.md docs/openapi/served.json; do
  if [ ! -f "$required" ]; then
    echo "error: $required is missing; the distribution would be incomplete" >&2
    exit 1
  fi
done

# The community path travels with the distribution, so the files it needs
# are checked here too: a package without them would download and then not
# run, which is the worst way to fail.
for required in \
  scripts/community-quickstart.sh \
  config/community/schema.json \
  config/community/policies.cedar \
  config/release.toml \
  docs/community/quickstart.md; do
  if [ ! -f "$required" ]; then
    echo "error: $required is missing; the community quickstart would not run" >&2
    exit 1
  fi
done

# Reserve the stage atomically. An existing path may belong to another run;
# neither its name nor its age is proof that this process may delete it.
mkdir -p "$OUT_DIR/stage"
if [ -e "$ARCHIVE" ] || [ -L "$ARCHIVE" ] || [ -e "$ARCHIVE.sha256" ] || [ -L "$ARCHIVE.sha256" ]; then
  echo "error: archive already exists; choose a fresh output directory: $OUT_DIR" >&2
  exit 1
fi
if ! mkdir -m 755 "$STAGE"; then
  echo "error: stage already exists or cannot be reserved; choose a fresh output directory: $STAGE" >&2
  exit 1
fi

# --- Build ------------------------------------------------------------------

echo "==> building the $PROFILE binary (production closure: --no-default-features)"
if [ -n "$CROSS_TARGET" ]; then
  command -v cargo-zigbuild >/dev/null 2>&1 \
    || { echo "error: HODEI_PACKAGE_TARGET needs cargo-zigbuild" >&2; exit 1; }
  cargo zigbuild ${PROFILE_FLAGS[@]+"${PROFILE_FLAGS[@]}"} --target "$CROSS_TARGET" --no-default-features \
    --features vendored-openssl --bin "$BIN_NAME"
  BUILD_DIR="${TARGET_DIR}/${TARGET}/${PROFILE}"
else
  cargo build ${PROFILE_FLAGS[@]+"${PROFILE_FLAGS[@]}"} --no-default-features --bin "$BIN_NAME"
  BUILD_DIR="${TARGET_DIR}/${PROFILE}"
fi

# The promise of the cut, checked here too: if the closure of what we are
# about to ship names the embedded engine, the package does not leave.
"$ROOT/scripts/check-production-closure.sh"

BIN_PATH="$(find "$BUILD_DIR" -maxdepth 1 -type f -name "$BIN_NAME" -perm -u+x | head -n 1)"
if [ -z "$BIN_PATH" ]; then
  echo "error: the release binary was not produced" >&2
  exit 1
fi

# --- Assemble ---------------------------------------------------------------

echo "==> assembling $PKG_NAME"
mkdir -p "$STAGE/bin" "$STAGE/config" "$STAGE/config/community"

install -m 0755 "$BIN_PATH" "$STAGE/bin/$BIN_NAME"
install -m 0644 "$CONFIG_FILE" "$STAGE/config/default.toml"

# The console travels with the API.
#
# The console is the interface of the service: a distribution that ships
# the API alone ships a server that nobody can look at. The build is made
# here, from the sources of the same commit, and the service is told where
# it is when it starts (`HODEI_CONSOLE__ROOT`).
echo "==> building the console"
"$ROOT/scripts/build-console.sh" "$STAGE/web" "$VERSION"

# The community quickstart travels with the distribution.
#
# The point of the distribution is that somebody can run it without a
# toolchain: the tutorial, the script that executes it and the templates
# of the laboratory have to be in the package, because the person who
# downloads it has nothing else. The production profile travels too, for
# the same reason: it is the profile an operator deploys, and it is the
# one the guard of the quickstart checks.
install -m 0644 config/release.toml "$STAGE/config/release.toml"
install -m 0644 config/community/schema.json "$STAGE/config/community/schema.json"
install -m 0644 config/community/policies.cedar "$STAGE/config/community/policies.cedar"
install -m 0755 scripts/community-quickstart.sh "$STAGE/community-quickstart.sh"
install -m 0644 docs/community/quickstart.md "$STAGE/QUICKSTART.md"

install -m 0644 README.md "$STAGE/README.md"
install -m 0644 LICENSE "$STAGE/LICENSE"
install -m 0644 CHANGELOG.md "$STAGE/CHANGELOG.md"

# Ship the exact snapshot embedded by the binary, not a legacy reference bundle.
mkdir -p "$STAGE/docs/openapi"
install -m 0644 docs/openapi/served.json "$STAGE/docs/openapi/served.json"

# --- Archive ----------------------------------------------------------------

echo "==> archiving"
# noclobber makes creation fail if another writer publishes either name.
# On failure leave this run's partial files for explicit reconciliation.
set -C

# Deterministic metadata: sorted entries, a fixed timestamp and no owner
# information, so two runs of this script at the same commit differ only in
# the bytes of the compiled binary itself.
SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct 2>/dev/null || echo 0)}"

tar \
  --sort=name \
  --mtime="@${SOURCE_DATE_EPOCH}" \
  --owner=0 --group=0 --numeric-owner \
  --pax-option=exthdr.name=%d/PaxHeaders/%f,delete=atime,delete=ctime \
  -C "$OUT_DIR/stage" -czf - "$PKG_NAME" > "$ARCHIVE"

( cd "$OUT_DIR" && sha256sum "$(basename "$ARCHIVE")" > "$(basename "$ARCHIVE").sha256" )

echo
echo "distribution: $ARCHIVE"
echo "sha256:      $(cut -d' ' -f1 < "$ARCHIVE.sha256")"
