#!/usr/bin/env bash
# Declara de forma visible si los tests de integracion contra Dgraph
# (`*_it`) van a ejecutarse de verdad. Cada target se salta a si mismo
# (exit 0) cuando HODEI_GRAPH_IT_ENDPOINT no esta definido; sin este
# aviso ese salto se leeria como un verde. Escribe el estado en
# target/uat/dgraph-it-status.txt para que quede como evidencia y registra
# HODEI_LAB_RUN_ID / HODEI_LAB_MANIFEST_PATH para trazabilidad con lab-doctor.sh.
set -euo pipefail

if [ -n "${HODEI_LAB_RUN_ID:-}" ]; then
    if ! [[ "${HODEI_LAB_RUN_ID}" =~ ^[A-Za-z0-9._:-]+$ ]]; then
        echo "ERROR: HODEI_LAB_RUN_ID has invalid format (expected [A-Za-z0-9._:-]+): ${HODEI_LAB_RUN_ID}" >&2
        exit 2
    fi
    export HODEI_LAB_RUN_ID
fi

if [ -n "${HODEI_LAB_MANIFEST_PATH:-}" ]; then
    export HODEI_LAB_MANIFEST_PATH
fi

mkdir -p target/uat
status=target/uat/dgraph-it-status.txt

emit_lab_ownership_metadata() {
    if [ -n "${HODEI_LAB_RUN_ID:-}" ]; then
        echo "HODEI_LAB_RUN_ID=${HODEI_LAB_RUN_ID}"
    fi
    if [ -n "${HODEI_LAB_MANIFEST_PATH:-}" ]; then
        echo "HODEI_LAB_MANIFEST_PATH=${HODEI_LAB_MANIFEST_PATH}"
    fi
}

if [ -z "${HODEI_GRAPH_IT_ENDPOINT:-}" ]; then
    {
        echo "NOT_RUN: HODEI_GRAPH_IT_ENDPOINT is not set."
        echo "The *_it targets of the 'integration (dgraph)' stage skip themselves"
        echo "and prove nothing. Start the Zero+Alpha (deploy/dgraph/compose.yaml)"
        echo "and export HODEI_GRAPH_IT_ENDPOINT to certify them."
        emit_lab_ownership_metadata
    } | tee "$status" >&2
else
    {
        echo "RUN: the *_it targets run against ${HODEI_GRAPH_IT_ENDPOINT}"
        emit_lab_ownership_metadata
    } | tee "$status"
fi
