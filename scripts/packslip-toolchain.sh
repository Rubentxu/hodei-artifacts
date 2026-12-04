#!/usr/bin/env bash
# The single detection of the laboratory of the packslip profile.
#
# The stage that runs the target and the target itself must agree on what
# "the laboratory is there" means. A status file that says NOT_RUN while
# the target runs is a stage that says nothing, and a target that runs
# while the stage says NOT_RUN is the same lie the other way around: this
# script is the one that decides, and both of them ask it.
#
# The layout is the layout the laboratory publishes: the client `mise` and
# the CLI of the reference tooling under `bin/`, the TLS material of the
# proxy under `proxy/tls/`, and the three identities of the profile under
# `keys/`.
#
# The usage is:
#
#   scripts/packslip-toolchain.sh [root]
#
# It prints the resolved paths, one `key=value` per line, and it fails
# when the laboratory is not there. The failure names the directory it
# searched: a message that says "the laboratory is not there" and not
# where it looked is a message that sends the reader to look everywhere.
set -euo pipefail

root="${1:-${HODEI_PACKSLIP_TOOLCHAIN:-/var/mnt/DiscoAgentic/tools/packslip-toolchain}}"

missing=()
need() {
  if [ ! -e "${root}/$1" ]; then
    missing+=("$1")
  fi
}

need "bin/mise"
need "bin/packslip"
need "proxy/tls/ca.pem"
need "proxy/tls/server.pem"
need "proxy/tls/server.key"
need "keys/release.key"
need "keys/release.pub"
need "keys/other.key"
need "keys/other.pub"

python=""
for candidate in /usr/bin/python3 /usr/local/bin/python3; do
  if [ -x "${candidate}" ]; then
    python="${candidate}"
    break
  fi
done
if [ -z "${python}" ]; then
  missing+=("python3")
fi

if [ "${#missing[@]}" -gt 0 ]; then
  {
    echo "the laboratory of the packslip profile is not there: ${root} has no ${missing[*]}"
    echo "the toolchain of the client was searched at ${root}"
  } >&2
  exit 1
fi

echo "root=${root}"
echo "mise=${root}/bin/mise"
echo "packslip=${root}/bin/packslip"
echo "python=${python}"
