#!/usr/bin/env bash
# Builds the web console of the service.
#
# # What it produces
#
#   <destination>/index.html
#   <destination>/assets/...
#
# # Why it is a script and not a shell history
#
# The release has to be regenerable from a commit: the same script, at the
# same commit, has to produce the same console. Assembling the files of the
# console by hand is how a distribution ends up shipping a document that
# names assets that are not there.
#
# # The address of the API is not compiled here
#
# The build runs without `VITE_API_BASE_URL`: the address of the API is
# written into the document that opens the console by the service that
# serves it, at runtime. A build that carried an address would only be
# valid on the machine that built it, and the console would talk to that
# machine instead of to the service that answers.
#
# The build is checked before it leaves: a console that carries the
# address of an API in its bytes is refused, because that is exactly the
# property the runtime configuration exists to guarantee.
#
# Usage: scripts/build-console.sh <destination-directory> [version]

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FRONTEND="$ROOT/frontend"
DESTINATION="${1:?usage: scripts/build-console.sh <destination-directory> [version]}"
VERSION="${2:-}"

# The destination is absolutized before the cd to frontend/ below: the
# rm/mkdir/cp at the end write there, and a relative destination resolved
# after that cd would land inside frontend/ instead of the caller's cwd.
# realpath -m is the mechanism lib-release-tree.sh already uses here.
DESTINATION="$(realpath -m "$DESTINATION")"

if [ ! -f "$FRONTEND/package.json" ]; then
  echo "error: $FRONTEND/package.json is missing; the console cannot be built" >&2
  exit 1
fi

command -v npm >/dev/null 2>&1 || {
  echo "error: npm is not available; the console cannot be built" >&2
  exit 1
}

cd "$FRONTEND"

# The dependencies are installed only when they are not there: a machine
# that has them already does not pay for the download again, and the
# build stays the same because the lock file is the same.
if [ ! -d "$FRONTEND/node_modules" ]; then
  echo "==> installing the dependencies of the console"
  npm ci --no-audit --no-fund
fi

echo "==> building the console"
# The environment is cleared on purpose: an inherited VITE_API_BASE_URL
# would compile the address of an API into the bundle.
env -u VITE_API_BASE_URL -u VITE_BASE_PATH \
  VITE_APP_VERSION="${VERSION}" \
  npm run build

BUILD="$FRONTEND/dist"
if [ ! -f "$BUILD/index.html" ]; then
  echo "error: the build of the console produced no index.html" >&2
  exit 1
fi

# The check of the property that the runtime configuration exists to
# guarantee: the bytes of the console carry no address of an API.
if grep -rlE 'localhost:[0-9]+' "$BUILD" >/dev/null 2>&1; then
  echo "error: the built console carries the address of an API (localhost:<port>); the address of the API is a runtime configuration and not a compiled value" >&2
  grep -rlE 'localhost:[0-9]+' "$BUILD" >&2
  exit 1
fi

rm -rf "$DESTINATION"
mkdir -p "$DESTINATION"
# The copy keeps the structure of the build: the document names the assets
# by the path they have inside it.
cp -R "$BUILD/." "$DESTINATION/"

echo "console: $DESTINATION"
