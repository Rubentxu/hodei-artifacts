#!/usr/bin/env bash
# The single decision about the laboratory of the packslip profile.
#
# The stage that runs the target, the target itself and the test ask this
# script, and they hear the same answer. The laboratory of the profile has
# **two** parts: the client `mise` and the reference tooling `packslip`,
# which live outside the repository, and the alpha of the catalog, against
# which the IT runs. A decision that looks at only one of them is a
# decision that can be wrong in the direction that matters: a stage that
# declares RUN while the target skips itself, or a target that skips
# itself while the stage declares that it ran.
#
# The usage is:
#
#   scripts/packslip-lab.sh [root]
#
# It prints the decision and the paths it resolved, one `key=value` per
# line, and it exits with:
#
#   0  the laboratory is complete: the target runs.
#   2  the alpha of the catalog is not there: there is no IT to run, the
#      target skips itself and the stage declares NOT_RUN.
#   3  the toolchain of the client is not there: the target cannot skip
#      itself (HODEI_REQUIRE_IT=1), so the stage FAILS.
#
# The alpha decides first: without it there is nothing to run, and the
# absence of the toolchain is a detail of a stage that is NOT_RUN anyway.
# The two conditions have different consequences and the exit code is what
# tells them apart: the absence of the alpha is a NOT_RUN, and the absence
# of the toolchain is a failure. The word that is printed says the same
# thing as the exit code: NOT_RUN where the stage does not run, and FAIL
# where it fails.
set -uo pipefail

root="${1:-${HODEI_PACKSLIP_TOOLCHAIN:-/var/mnt/DiscoAgentic/tools/packslip-toolchain}}"
here="$(cd "$(dirname "$0")" && pwd)"
detector="${here}/packslip-toolchain.sh"

alpha="${HODEI_GRAPH_IT_ENDPOINT:-}"

toolchain_failed=0
paths="$("${detector}" "${root}" 2>&1)" || toolchain_failed=1

if [ -z "${alpha}" ]; then
    echo "NOT_RUN: the alpha of the catalog is not there: HODEI_GRAPH_IT_ENDPOINT is not set."
    echo "The packslip target proves nothing without it: the whole 'integration (dgraph)' stage is NOT_RUN."
    echo "the toolchain of the client was searched at ${root}"
    echo "${paths}"
    exit 2
fi

if [ "${toolchain_failed}" -ne 0 ]; then
    # The stage FAILS here: the target cannot skip itself because
    # HODEI_REQUIRE_IT=1, so a NOT_RUN here would declare a run that never
    # happened. The word says what the exit code says.
    echo "FAIL: the toolchain of the client is not there."
    echo "${paths}"
    echo "The packslip target FAILS in this stage, because HODEI_REQUIRE_IT=1:"
    echo "a target that skips itself without the real client proves nothing."
    exit 3
fi

echo "RUN: the packslip target runs with the client of ${root} against ${alpha}"
echo "${paths}"
exit 0
