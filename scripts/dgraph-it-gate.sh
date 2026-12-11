#!/usr/bin/env bash
# Declara de forma visible si los tests de integracion contra Dgraph
# (`*_it`) van a ejecutarse de verdad. Cada target se salta a si mismo
# (exit 0) cuando HODEI_GRAPH_IT_ENDPOINT no esta definido; sin este
# aviso ese salto se leeria como un verde. Escribe el estado en
# target/uat/dgraph-it-status.txt para que quede como evidencia y registra
# HODEI_LAB_RUN_ID / HODEI_LAB_MANIFEST_DIR / HODEI_LAB_MANIFEST_PATH para
# trazabilidad con lab-doctor.sh.
#
# El estado se queda en `target/uat`: su ruta es parte del contrato de la
# pipeline, que lo lee como fichero de salto. Lo que si es de la corrida es
# quien lo escribe, y por eso el estado dice a que corrida de UAT
# pertenece (HODEI_UAT_RUN_ID).
#
# Contrato de identidad raiz/hijo:
#   - Si HODEI_LAB_RUN_ID viene definido se valida ([A-Za-z0-9._:-]+) y se
#     exporta tal cual; es la identidad RAIZ de la ejecucion.
#   - Si no viene definido, el gate genera una identidad raiz unica
#     (hodei-gate-<pid>-<timestamp>-<rand>), la valida y la exporta, de modo
#     que cada ejecucion del gate tenga ownership propio y verificable.
#   - Si HODEI_LAB_MANIFEST_DIR no viene definido, se crea y exporta
#     ${TMPDIR:-/tmp}/hodei-lab-manifests/<HODEI_LAB_RUN_ID>: un directorio
#     EXCLUSIVO por ejecucion raiz (nunca bajo target/uat, que es evidencia
#     permanente que lab-doctor.sh no borra). Cada laboratorio hijo escribe
#     su manifiesto propio <dir>/<child_run_id>.manifest dentro.
#   - HODEI_LAB_MANIFEST_PATH se mantiene como passthrough si ya viene
#     definido (tests/support/graph_lab.rs deriva de el una ruta exclusiva
#     por instancia).
set -euo pipefail

if [ -n "${HODEI_LAB_RUN_ID:-}" ]; then
    if ! [[ "${HODEI_LAB_RUN_ID}" =~ ^[A-Za-z0-9._:-]+$ ]]; then
        echo "ERROR: HODEI_LAB_RUN_ID has invalid format (expected [A-Za-z0-9._:-]+): ${HODEI_LAB_RUN_ID}" >&2
        exit 2
    fi
    export HODEI_LAB_RUN_ID
else
    # Generate and export a unique, validated root identity for this run.
    gate_ts="$(date +%s%N 2>/dev/null || date +%s)"
    gate_rand="${RANDOM:-0}${RANDOM:-0}${RANDOM:-0}"
    candidate_run_id="hodei-gate-$$-${gate_ts}-${gate_rand}"
    if ! [[ "${candidate_run_id}" =~ ^[A-Za-z0-9._:-]+$ ]]; then
        echo "ERROR: generated HODEI_LAB_RUN_ID has invalid format: ${candidate_run_id}" >&2
        exit 2
    fi
    HODEI_LAB_RUN_ID="${candidate_run_id}"
    export HODEI_LAB_RUN_ID
fi

if [ -n "${HODEI_LAB_MANIFEST_DIR:-}" ]; then
    export HODEI_LAB_MANIFEST_DIR
else
    HODEI_LAB_MANIFEST_DIR="${TMPDIR:-/tmp}/hodei-lab-manifests/${HODEI_LAB_RUN_ID}"
    export HODEI_LAB_MANIFEST_DIR
fi
mkdir -p "${HODEI_LAB_MANIFEST_DIR}"

if [ -n "${HODEI_LAB_MANIFEST_PATH:-}" ]; then
    export HODEI_LAB_MANIFEST_PATH
fi

# A pipeline run writes both statuses under its own evidence root; direct
# invocation keeps the historical target/uat location.
status_root="${HODEI_UAT_ROOT:-target/uat}"
mkdir -p "$status_root"
status="$status_root/dgraph-it-status.txt"

emit_lab_ownership_metadata() {
    echo "HODEI_LAB_RUN_ID=${HODEI_LAB_RUN_ID}"
    echo "HODEI_LAB_MANIFEST_DIR=${HODEI_LAB_MANIFEST_DIR}"
    if [ -n "${HODEI_LAB_MANIFEST_PATH:-}" ]; then
        echo "HODEI_LAB_MANIFEST_PATH=${HODEI_LAB_MANIFEST_PATH}"
    fi
    # La corrida de UAT a la que pertenece este estado. El fichero de
    # estado se queda en el sitio de siempre --su ruta es parte del
    # contrato de la pipeline--, pero la corrida a la que pertenece se
    # escribe aqui: un estado sin dueño no se puede atribuir a ninguna
    # corrida.
    if [ -n "${HODEI_UAT_RUN_ID:-}" ]; then
        echo "HODEI_UAT_RUN_ID=${HODEI_UAT_RUN_ID}"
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

# El laboratorio del perfil packslip (HSP-378): el cliente real `mise` y la
# herramienta de referencia `packslip` viven fuera del repositorio, y su IT
# necesita ademas el alpha del catalogo. Su estado se declara en su propio
# fichero, y no en el del gate: una linea NOT_RUN en el fichero del gate
# marcaria como NO_CORRIDO un target que si se ha corrido.
#
# La deteccion del laboratorio es **una** y tiene **dos** predicados: el
# toolchain del cliente esta, y el alpha del catalogo esta. El gate, el
# target y el propio test preguntan al mismo script
# (`scripts/packslip-lab.sh`), y el script decide con los dos: un fichero de
# estado que declara RUN mientras el target se salta a si mismo, o al reves,
# es la confusion que este gate existe para evitar.
#
# El codigo de salida del script distingue los dos casos, porque sus
# consecuencias son distintas: sin alpha no hay IT que correr y el target
# se salta a si mismo (NOT_RUN), y sin toolchain el target no puede
# saltarse (HODEI_REQUIRE_IT=1) y la etapa falla.
packslip_status="$status_root/packslip-it-status.txt"
packslip_toolchain="${HODEI_PACKSLIP_TOOLCHAIN:-/var/mnt/DiscoAgentic/tools/packslip-toolchain}"
packslip_detector="$(dirname "$0")/packslip-lab.sh"
packslip_code=0
packslip_paths="$("${packslip_detector}" "${packslip_toolchain}" 2>&1)" || packslip_code=$?
case "${packslip_code}" in
    0)
        echo "${packslip_paths}" | tee "$packslip_status"
        ;;
    *)
        echo "${packslip_paths}" | tee "$packslip_status" >&2
        ;;
esac
