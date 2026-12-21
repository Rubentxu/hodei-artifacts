#!/usr/bin/env bash
#
# Las pruebas de lo que ha cambiado.
#
# La pipeline de `pipeline.kts` es la PUERTA DE LA ENTREGA: ocho etapas
# sobre el workspace entero. Es la puerta que dice si el repositorio
# entero esta bien, y por eso no se puede abrir cada diez minutos.
#
# Este script es la puerta del dia a dia: mira lo que ha cambiado contra
# la rama base, deduce los paquetes afectados --y los que dependen de
# ellos-- y corre SOLO sus pruebas, mas el formato y los avisos de
# esos mismos paquetes.
#
# Que se corre lo decide `scripts/test-affected.py`: la decision necesita
# los metadatos del workspace --que fichero es de que paquete y quien
# depende de quien-- y eso es una pregunta de datos, no de shell. Aqui se
# decide COMO se corre, y se informa del resultado.
#
# Fallar es honesto: si la rama base no existe, si el diff no se puede
# resolver o si los metadatos no se pueden leer, el script falla con un
# motivo. Un gate que no se ha ejecutado es NOT_RUN, y un NOT_RUN nunca
# cuenta como PASS.
#
# Las garantias del plan son OBLIGATORIAS (HSP-398 F14): una garantia
# obligatoria sin resultado ejecutado -- nunca corrio, solo omitidas,
# cancelada u omisiones no declaradas -- fuerza NOT_RUN del informe y
# salida 1. Las omisiones legitimas son solo las DECLARADAS por el
# toolchain de la propia garantia: un #[ignore] que el binario lista en
# --list, o una valla doctest ```ignore cuya linea coincide con el nombre
# del doctest en el log. Toda otra omission nunca es un pase.
#
# Las garantias que ejecutaron y pasaron dejan RECIBO (HSP-398 F15) en
# target/test-affected/receipts-v4/: la identidad del recibo es SOLO sus
# entradas relevantes (fuentes que cubre + SHA del artefacto compilado);
# la del corredor (agente, sesion, tarea) queda como procedencia y nunca
# invalida nada. Una re-corrida con las mismas entradas reutiliza el
# recibo sin re-ejecutar; solo cambia una entrada relevante para
# invalidarlo. Y una corrida parcial mas una reevaluacion --only-gates
# acreditan el conjunto: lo fuera de la seleccion se acredita con su
# recibo cuando esta corrida puede probar su frescura; sin recibo valido,
# NOT_RUN.
#
# El uso:
#
#   scripts/test-affected.sh [rama-base]
#
# Con la rama base por defecto `main`. Y con las opciones:
#
#   --no-clippy     no corre el formato ni los avisos (solo las pruebas)
#   --no-tests      no corre las pruebas (solo formato y avisos)
#   --openapi       corre el gate del contrato aunque no haya cambios
#   --plan          solo calcula y ensena el plan: no corre nada
#   --no-bounded    corre sin los limites de recursos de `bounded`
#   --budget-seconds N  presupuesto de pared de la ejecucion: al agotarse se
#                 paran con fencing los grupos de proceso propios, lo no
#                 corrido queda NOT_RUN con motivo, el candidato y la
#                 evidencia se guardan y se propone la reevaluacion
#                 seleccionable (--only-gates)
#   --only-gates A,B    corre solo esos gates; el resto queda NOT_RUN con
#                 motivo, salvo que su recibo de ejecucion sea valido para
#                 esta corrida (composicion: la union queda acreditada;
#                 una corrida parcial sin composicion nunca cuenta como
#                 verde entero)
#   --report RUTA   donde escribe el informe JSON
#
# Every invocation keeps its own target/test-affected/run.<nonce>/ evidence.
# (plan, schedule, results, phases, output y logs): dos corridas
# concurrentes en el mismo checkout no se pisan (HSP-397). La cancelacion
# (presupuesto, TERM/INT) re-verifica la identidad de cada grupo registrado
# antes de senalar y registra por ROL (worker/paso), de modo que el
# unregister del paso no deja al worker sin cobertura.
#
# Salida: 0 si todo esta bien, 1 si algo falla.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
PLANNER="${SCRIPT_DIR}/test-affected.py"

BASE_REF="main"
RUN_CLIPPY=1
RUN_TESTS=1
RUN_OPENAPI=0
SPLIT_TARGETS=1
PLAN_ONLY=0
USE_BOUNDED="auto"
REPORT_PATH=""
BUDGET_SECONDS="0"
ONLY_GATES=""

while [ $# -gt 0 ]; do
    case "$1" in
        --no-clippy) RUN_CLIPPY=0 ;;
        --no-tests) RUN_TESTS=0 ;;
        --openapi) RUN_OPENAPI=1 ;;
        --no-split-targets) SPLIT_TARGETS=0 ;;
        --plan) PLAN_ONLY=1 ;;
        --no-bounded) USE_BOUNDED="0" ;;
        --budget-seconds)
            shift
            BUDGET_SECONDS="${1:-}"
            ;;
        --only-gates)
            shift
            ONLY_GATES="${1:-}"
            ;;
        --report)
            shift
            REPORT_PATH="${1:-}"
            if [ -z "${REPORT_PATH}" ]; then
                echo "--report necesita una ruta" >&2
                exit 2
            fi
            ;;
        -h|--help)
            awk 'NR>1 && /^#/ {sub(/^# ?/, ""); print; next} NR>1 {exit}' "${BASH_SOURCE[0]}"
            exit 0
            ;;
        *) BASE_REF="$1" ;;
    esac
    shift
done

if [ ! -f "${PLANNER}" ]; then
    echo "falta el planificador ${PLANNER}: no se puede saber que hay que correr" >&2
    exit 1
fi

case "${BUDGET_SECONDS}" in
    ""|0) BUDGET_SECONDS="0" ;;
    *[!0-9]*)
        echo "--budget-seconds necesita un entero positivo, recibido: '${BUDGET_SECONDS}'" >&2
        exit 2
        ;;
esac
if [ -n "${ONLY_GATES}" ] && [ "${PLAN_ONLY}" = "1" ]; then
    echo "--only-gates con --plan no filtra nada: un plan no ejecuta gates" >&2
    exit 2
fi

# ───────────────────────── el repositorio ─────────────────────────

if ! GIT_ROOT="$(git -C "${ROOT}" rev-parse --show-toplevel 2>/dev/null)"; then
    echo "este directorio no esta dentro de un repositorio git:" >&2
    echo "sin el no se puede saber que ha cambiado: no se ejecuta ninguna prueba" >&2
    exit 1
fi
cd "${GIT_ROOT}"

# A pipeline may isolate its history under its own run root. Refuse paths
# outside this checkout, aliases through symlinks, and ambiguous run IDs
# before creating or deleting any run state. The default remains unchanged.
HISTORY_DIR="${GIT_ROOT}/target/reports"
if [ -n "${HODEI_TEST_COST_REPORTS_DIR:-}" ]; then
    if ! HISTORY_DIR="$(python3 -I - "${GIT_ROOT}" "${HODEI_TEST_COST_REPORTS_DIR}" <<'PY'
import os
from pathlib import Path
import re
import sys

repo = Path(sys.argv[1]).resolve()
requested = Path(os.path.abspath(sys.argv[2]))
resolved = requested.resolve()
try:
    parts = requested.relative_to(repo / 'target' / 'pipeline-runs').parts
except ValueError:
    parts = ()
if (resolved != requested or len(parts) != 3 or parts[1:] != ('target', 'reports')
        or not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9._-]{0,127}', parts[0])):
    print('invalid HODEI_TEST_COST_REPORTS_DIR: expected target/pipeline-runs/<run-id>/target/reports without symlinks', file=sys.stderr)
    sys.exit(2)
print(requested)
PY
    )"; then
        exit 2
    fi
fi

# ───────────────────────── lo que ha cambiado ─────────────────────────

# La rama base tiene que EXISTIR. Sin ella no hay diff, y sin diff no hay
# nada que probar: un script que no sabe que ha cambiado no puede decir que
# lo que ha cambiado esta bien.
if ! BASE_COMMIT="$(git rev-parse --verify --quiet "${BASE_REF}^{commit}")"; then
    echo "la rama base '${BASE_REF}' no existe en este repositorio" >&2
    echo "sin ella no se puede saber que ha cambiado: no se ejecuta ninguna prueba" >&2
    exit 1
fi

# Y tiene que haber un ancestro comun: sin el, el diff no significa nada.
if ! MERGE_BASE="$(git merge-base "${BASE_COMMIT}" HEAD)"; then
    echo "la rama base '${BASE_REF}' y HEAD no comparten ningun ancestro comun:" >&2
    echo "no se puede comparar lo que ha cambiado: no se ejecuta ninguna prueba" >&2
    exit 1
fi

if ! DIFF_FILES="$(git diff --name-only "${BASE_COMMIT}...HEAD")"; then
    echo "no se puede comparar HEAD contra '${BASE_REF}'" >&2
    echo "no se ejecuta ninguna prueba: un diff que no se resuelve no es un diff vacio" >&2
    exit 1
fi

# Los cambios que aun no estan committeados tambien son cambios: quien
# esta trabajando toca ficheros, no ramas.
WORKTREE_FILES="$(git status --porcelain --untracked-files=all | cut -c4- | sed 's/^.* -> //')"

FILES="$(printf '%s\n%s\n' "${DIFF_FILES}" "${WORKTREE_FILES}" | sed '/^$/d' | sort -u)"

HEAD_COMMIT="$(git rev-parse HEAD)"
BRANCH="$(git rev-parse --abbrev-ref HEAD 2>/dev/null || echo HEAD)"

# ───────────────────────── el plan ─────────────────────────

# Every invocation reserves a fresh directory atomically. A dead PID does
# not prove ownership of its old directory, so previous evidence is retained.
PLAN_DIR="${GIT_ROOT}/target/test-affected"
mkdir -p "${PLAN_DIR}"
RUN_DIR="$(mktemp -d "${PLAN_DIR}/run.XXXXXXXXXXXX")"
RUN_ID="${RUN_DIR##*/}"
mkdir "${RUN_DIR}/logs"

if [ -z "${REPORT_PATH}" ]; then
    REPORT_PATH="${RUN_DIR}/report.json"
elif [ "${REPORT_PATH#/}" = "${REPORT_PATH}" ]; then
    REPORT_PATH="${GIT_ROOT}/${REPORT_PATH}"
fi

PLAN_EXTRA_ARGS=()
if [ "${SPLIT_TARGETS}" = "0" ]; then
    PLAN_EXTRA_ARGS+=(--no-split-targets)
fi

if ! printf '%s\n' "${FILES}" | python3 "${PLANNER}" plan \
        --root "${GIT_ROOT}" \
        --base-requested "${BASE_REF}" \
        --base-commit "${BASE_COMMIT}" \
        --merge-base "${MERGE_BASE}" \
        --commit "${HEAD_COMMIT}" \
        --branch "${BRANCH}" \
        --clippy "${RUN_CLIPPY}" \
        --fmt "${RUN_CLIPPY}" \
        --tests "${RUN_TESTS}" \
        --force-openapi "${RUN_OPENAPI}" \
        "${PLAN_EXTRA_ARGS[@]}" \
        --out "${RUN_DIR}/plan.json" \
        --tsv "${RUN_DIR}/plan.tsv"; then
    echo "no se pudo calcular el plan de lo afectado: no se ejecuta ninguna prueba" >&2
    exit 1
fi

echo "── comparacion ──"
echo "  base: ${BASE_REF} -> ${BASE_COMMIT} (ancestro comun ${MERGE_BASE})"
echo "  commit: ${HEAD_COMMIT} (${BRANCH})"
echo "  corrida: ${RUN_DIR}"
echo "  ficheros cambiados: $(printf '%s\n' "${FILES}" | grep -c . || true)"

python3 "${PLANNER}" explain --plan "${RUN_DIR}/plan.json"

# ─────────────────── la seleccion de reevaluacion ───────────────────

# --only-gates (HSP-392): reevaluacion seleccionable. Los gates fuera de la
# seleccion se declaran NOT_RUN con su motivo: una corrida parcial nunca
# cuenta como verde entero.
declare -A ONLY_GATES_SET=()
if [ -n "${ONLY_GATES}" ]; then
    PLAN_GATES="$(python3 - "${RUN_DIR}/plan.json" <<'PYSEL'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as handle:
    plan = json.load(handle)
for gate in plan.get("gates", []):
    print(gate["gate"])
PYSEL
)"
    IFS=',' read -r -a SELECTED_GATES <<< "${ONLY_GATES}"
    for SELECTED in "${SELECTED_GATES[@]}"; do
        SELECTED="$(printf '%s' "${SELECTED}" | tr -d '[:space:]')"
        [ -n "${SELECTED}" ] || continue
        if ! printf '%s\n' "${PLAN_GATES}" | grep -q -x -- "${SELECTED}"; then
            echo "--only-gates: el gate '${SELECTED}' no existe en el plan" >&2
            exit 2
        fi
        ONLY_GATES_SET["${SELECTED}"]=1
    done
    echo "── seleccion ──"
    echo "  --only-gates: solo se ejecutan los gates de la seleccion; el resto queda NOT_RUN"
fi

# ───────────────────────── los limites ─────────────────────────

# `bounded` es un tope opcional de recursos: donde esta, se usa; donde no
# esta, se corre igual, pero se dice. Los limites no son la garantia: la
# garantia es que el gate se ha ejecutado.
if [ "${USE_BOUNDED}" = "auto" ]; then
    if command -v bounded >/dev/null 2>&1; then
        USE_BOUNDED=1
        LIMITS="bounded"
    else
        USE_BOUNDED=0
        LIMITS="none (bounded no esta instalado)"
    fi
elif [ "${USE_BOUNDED}" = "0" ]; then
    LIMITS="none (--no-bounded)"
else
    LIMITS="bounded"
fi

# Resolve bounded parallelism for the isolated lane (HODEI_AFFECTED_JOBS,
# default min(4, nproc)). Exclusive gates always run strictly serially (1 at a time).
if [ -n "${HODEI_AFFECTED_JOBS:-}" ]; then
    if [[ ! "${HODEI_AFFECTED_JOBS}" =~ ^[1-9][0-9]*$ ]]; then
        echo "HODEI_AFFECTED_JOBS debe ser un entero positivo, recibido: '${HODEI_AFFECTED_JOBS}'" >&2
        exit 2
    fi
    MAX_JOBS="${HODEI_AFFECTED_JOBS}"
else
    DETECTED_CPUS="$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)"
    case "${DETECTED_CPUS}" in
        ''|*[!0-9]*|0) DETECTED_CPUS=1 ;;
    esac
    if [ "${DETECTED_CPUS}" -gt 4 ]; then
        MAX_JOBS=4
    else
        MAX_JOBS="${DETECTED_CPUS}"
    fi
fi

echo "── limites ──"
if [ "${USE_BOUNDED}" = "1" ]; then
    echo "  bounded: los gates se corren con el tope de recursos de la maquina"
else
    echo "  bounded no se usa: los gates se corren sin el tope de recursos (${LIMITS})"
fi
echo "  parallel_isolated: hasta ${MAX_JOBS} gates en paralelo (serial_exclusive: 1 a la vez)"

# ───────────────────────── la ejecucion ─────────────────────────

if [ "${PLAN_ONLY}" = "1" ]; then
    echo "── plan ──"
    echo "  no se ejecuta nada: es un plan, no un resultado"
    python3 "${PLANNER}" report \
        --plan "${RUN_DIR}/plan.json" \
        --out "${REPORT_PATH}" \
        --mode plan \
        --limits "${LIMITS}" \
        --effective-jobs "${MAX_JOBS}" \
        --cache-temperature "${HODEI_CACHE_TEMPERATURE:-unknown}" \
        --configuration "${HODEI_CONFIGURATION:-UNKNOWN}"
    exit 0
fi

SCHEDULE_DIR="${RUN_DIR}/schedule"
COMPILE_STATUS_DIR="${SCHEDULE_DIR}/compile_status"
RESULTS_DIR="${RUN_DIR}/results.d"
PHASES_DIR="${RUN_DIR}/phases.d"
OUTPUT_DIR="${RUN_DIR}/output.d"

mkdir -p "${RUN_DIR}/logs" "${SCHEDULE_DIR}" "${COMPILE_STATUS_DIR}" "${RESULTS_DIR}" "${PHASES_DIR}" "${OUTPUT_DIR}"

RESULTS="${RUN_DIR}/results.tsv"
: > "${RESULTS}"

# Per-phase measurements (HSP-290): one row per measured step of a gate with
# gate, phase, status, duration_ms, cpu_user_ms, cpu_sys_ms, max_rss_kib.
# CPU and RSS come from GNU time (rusage of the reaped process tree); where
# the host has no GNU time they are written as UNKNOWN, never as zero.
PHASES="${RUN_DIR}/phases.tsv"
: > "${PHASES}"

HAVE_TIME=0
if [ -x /usr/bin/time ] && /usr/bin/time -f '%U' true >/dev/null 2>&1; then
    HAVE_TIME=1
fi

now_ms() {
    local value
    value="$(date +%s%3N 2>/dev/null || true)"
    case "${value}" in
        ''|*[!0-9]*) echo $(( $(date +%s) * 1000 )) ;;
        *) echo "${value}" ;;
    esac
}

sanitize_key() {
    printf '%s' "$1" | tr ':/ ' '___'
}

# ───────── presupuesto de entrega y cancelacion (HSP-392 + HSP-397) ─────────
#
# `--budget-seconds N` pone un presupuesto de pared a la ejecucion. Al
# agotarse: se paran SOLO los grupos de proceso que este script registro
# para sus propios pasos (fencing: cada paso corre en su propio grupo con
# `set -m` y el vigilante manda TERM, y tras una gracia KILL, a esos grupos
# y a ninguno mas de la maquina), todo gate no ejecutado queda NOT_RUN con
# su motivo (un cancelado no es un FAIL y nunca es un PASS), el candidato y
# la evidencia quedan guardados (plan, results, phases, logs, informe) y se
# propone la reevaluacion seleccionable con --only-gates.
#
# Cancellation state and budget flags live in the uniquely reserved run
# directory. An orphaned watchdog cannot affect another run's registry.
#
# El registro es POR ROL (HSP-397 F13): en la lane paralela el paso comparte
# el grupo del worker (bash 5.3: hereda el grupo), asi que un registro de un
# solo fichero por pgid se lo disputan dos roles. El paso registra
# `<pgid>.step` y el worker `<pgid>.worker`: el unregister del paso solo
# borra su fichero y el registro del worker sobrevive; un presupuesto que
# expira DESPUES de terminar un paso todavia alcanza al worker vivo.
#
# Cada fichero guarda el TOKEN DE IDENTIDAD del lider del grupo:
# `<lider_pid> <lider_lstart>`. ANTES DE CADA SENAL se re-verifica el token
# contra ps: si el lider ya no existe, o existe pero su lstart difiere (el
# pid se reciclo en otro proceso) o ya no lidera ese grupo, NO se senala
# nada. Un pgid reciclado jamas recibe una senal de este script.
BUDGET_ACTIVE=0
WORKERS_DIR="${RUN_DIR}/workers.d"
EXPIRED_FLAG="${RUN_DIR}/budget.expired"
WATCHDOG_PID=""

# Identity token of a live process: "<pgid> <lstart>", whitespace
# normalized, LC_ALL=C so the date format does not drift. Empty when the
# process is gone.
group_identity_token() {
    local token
    token="$(LC_ALL=C ps -o pgid=,lstart= -p "$1" 2>/dev/null || true)"
    printf '%s' "${token}" | sed 's/[[:space:]]\{1,\}/ /g; s/^ //; s/ $//'
}

register_group() {
    # register_group <pgid> <role> <leader_pid>: the file name carries the
    # role, the content carries the leader's identity token.
    local pgid="$1" role="$2" leader="$3" token
    token="$(group_identity_token "${leader}")"
    printf '%s\n' "${token}" > "${WORKERS_DIR}/${pgid}.${role}"
}

align_step_registration() {
    # align_step_registration <step_pid> <expected_pgid> <role>: cross-check
    # the deduced pgid against ps once the step is running. The registration
    # already exists, so this only ever CORRECTS it: if the step is gone,
    # there is nothing to align; if the observed group matches, nothing
    # changes; if it differs, the registration moves to the observed group
    # (the group leader is the process whose pid equals the pgid).
    local step_pid="$1" expected_pgid="$2" role="$3" observed
    observed="$(LC_ALL=C ps -o pgid= -p "${step_pid}" 2>/dev/null || true)"
    observed="$(printf '%s' "${observed}" | tr -d '[:space:]')"
    [ -n "${observed}" ] || return 0
    [ "${observed}" != "${expected_pgid}" ] || return 0
    case "${observed}" in ''|*[!0-9]*) return 0 ;; esac
    unregister_group "${expected_pgid}" "${role}"
    register_group "${observed}" "${role}" "${observed}"
}

unregister_group() {
    # Only the exact role file: the worker's registration survives the
    # step's unregister (HSP-397 F13).
    rm -f "${WORKERS_DIR}/$1.$2"
}

budget_expired() {
    [ -f "${EXPIRED_FLAG}" ]
}

# Re-verify BEFORE every signal: the recorded token must match the live
# process table, or nothing is signaled. A recycled pgid never gets a
# signal from this script (HSP-397).
group_identity_matches() {
    local reg_file="$1" record leader lstart observed pgid
    # The pgid comes from the registration file's NAME, the token from its
    # content: both must name the same leader, or nothing is signaled. A
    # file named after one group while holding another leader's token
    # verifies nothing (HSP-397 review hardening).
    pgid="$(basename "${reg_file}")"
    pgid="${pgid%%.*}"
    case "${pgid}" in ''|*[!0-9]*) return 1 ;; esac
    record="$(cat "${reg_file}" 2>/dev/null || true)"
    record="$(printf '%s' "${record}" | sed 's/[[:space:]]\{1,\}/ /g; s/^ //; s/ $//')"
    leader="${record%% *}"
    lstart="${record#* }"
    [ "${leader}" = "${pgid}" ] || return 1
    case "${leader}" in ''|*[!0-9]*) return 1 ;; esac
    [ -n "${lstart}" ] || return 1
    observed="$(group_identity_token "${leader}")"
    [ "${observed}" = "${leader} ${lstart}" ] || return 1
    return 0
}

# Cancel registered groups: re-verify identity, then signal. Never trust a
# registration file blindly, never signal anything this script did not
# register (fencing, HSP-392).
signal_registered_groups() {
    local signal="$1" reg pgid
    [ -d "${WORKERS_DIR}" ] || return 0
    for reg in "${WORKERS_DIR}"/*; do
        [ -e "${reg}" ] || continue
        pgid="$(basename "${reg}")"
        pgid="${pgid%%.*}"
        case "${pgid}" in ''|*[!0-9]*) continue ;; esac
        if group_identity_matches "${reg}"; then
            kill "${signal}" -- "-${pgid}" 2>/dev/null || true
        fi
    done
}

# El vigilante del presupuesto: espera la fecha limite, declara el
# agotamiento y frena los grupos registrados. No mira ninguna otra cosa de
# la maquina: lo que no registro este script no es candidato. Vuelve a
# pasar TERM durante la gracia: un paso que se registra DESPUES del
# agotamiento (ventana lanzamiento->registro) lo alcanza un pase posterior;
# los que se registran aun mas tarde se cancelan a si mismos (comprobacion
# tras el registro en run_step y en la lane), asi que la ventana queda
# acotada por ambos lados.
budget_watchdog() {
    local deadline="$1" waited
    # Granularidad fina al acercarse a la fecha limite: el TERM no llega
    # hasta un segundo tarde, que es justo la ventana que este fix acota.
    while [ "$(now_ms)" -lt "${deadline}" ]; do
        sleep 0.25
    done
    : > "${EXPIRED_FLAG}"
    signal_registered_groups "-TERM"
    waited=0
    while [ "${waited}" -lt 5 ]; do
        sleep 1
        waited=$(( waited + 1 ))
        signal_registered_groups "-TERM"
    done
    signal_registered_groups "-KILL"
}

# La seleccion --only-gates cubre algun gate de este grupo de compilacion.
group_has_selected_gate() {
    [ -f "${SCHEDULE_DIR}/compile_plan_groups.tsv" ] || return 1
    awk -F'\t' -v grupo="$1" -v sel="${ONLY_GATES}" '
        BEGIN { n = split(sel, partes, ","); for (i in partes) wanted[partes[i]] = 1 }
        $1 == grupo && ($2 in wanted) { found = 1 }
        END { exit found ? 0 : 1 }
    ' "${SCHEDULE_DIR}/compile_plan_groups.tsv"
}

write_result_file() {
    local file="$1" gate="$2" status="$3" duration="$4" exit_code="$5" note="$6"
    printf '%s\t%s\t%s\t%s\t%s\n' "${gate}" "${status}" "${duration}" "${exit_code}" "${note}" > "${file}"
}

# ───────── recibos de ejecucion reutilizables (HSP-398 F15) ─────────
#
# Un recibo acredita una garantia ya pagada: un gate que ejecuto y paso con
# unas ENTRADAS concretas (fuentes que cubre + SHA del artefacto compilado).
# Su identidad nunca incluye quien corre: una garantia acreditada no se
# re-ejecuta porque cambie el agente, la sesion o la tarea; se invalida
# SOLO cuando cambia una entrada relevante. La tienda vive fuera de los
# run.* (target/test-affected/receipts-v4), shared across new invocations.
# Legacy PASS is never imported. Uncertain reservations do not expire and
# block only their guarantee until explicit quarantine or attested reopening
# via `test-affected.py receipts-v4-recover` (never a missing PID).
declare -A RECEIPT_DECISION=()
declare -A RECEIPT_ID=()
declare -A RECEIPT_LOG=()
declare -A PREFLIGHT_STATUS=()
declare -A PREFLIGHT_NOTE=()
declare -A PREFLIGHT_CMD=()
PREFLIGHT_FAILED=0
RECEIPTS_STORE="${PLAN_DIR}/receipts-v4"

write_receipt_result() {
    # Credit a gate from its execution receipt: results.tsv carries the
    # RECEIPT status (the report maps it to PASS with accreditation
    # "receipt": never a silent PASS, always traceable to the receipt).
    local res_file="$1" phase_file="$2" gate="$3"
    local rid rlog
    rid="${RECEIPT_ID[${gate}]:--}"
    rlog="${RECEIPT_LOG[${gate}]:--}"
    write_result_file "${res_file}" "${gate}" "RECEIPT" 0 0 \
        "recibo ${rid} reutilizado (entradas identicas); log original: ${rlog}"
    append_phase_file "${phase_file}" "${gate}" execution RECEIPT 0 UNKNOWN UNKNOWN UNKNOWN
    printf '  %-28s %-8s %s\n' "${gate}" "RECEIPT" "${rid}"
}

# Whether a gate outside the --only-gates selection may be credited from
# its receipt: preflight must pass, and a cargo test gate needs its compile
# group to have PASSED this run (freshness of the artifact is proven per run);
# a gate without a compile group binds to file inputs and needs no build.
receipt_credit_ok() {
    local gate="$1" compile_group="$2"
    [ "${PREFLIGHT_FAILED}" -eq 0 ] || return 1
    [ "${PREFLIGHT_STATUS[${gate}]:-OK}" = "OK" ] || return 1
    # An excluded installer gate must not bypass the same preflight as an
    # executed gate when composing a partial run from previous receipts.
    if [ "${gate}" = "scripts:installer" ] && ! command -v gpg >/dev/null 2>&1; then
        return 1
    fi
    [ "${RECEIPT_DECISION[${gate}]:-}" = "reuse" ] || return 1
    if [ "${compile_group}" = "-" ] || [ -z "${compile_group}" ]; then
        return 0
    fi
    local safe_group status_file cp_status
    safe_group="$(sanitize_key "${compile_group}")"
    status_file="${COMPILE_STATUS_DIR}/${safe_group}.tsv"
    [ -f "${status_file}" ] || return 1
    # The status file is US-separated (\x1f): field 1 is the group status.
    IFS=$'\x1f' read -r cp_status _ < "${status_file}"
    [ "${cp_status}" = "PASS" ]
}

append_phase_file() {
    # file, gate, phase, status, duration, user, sys, rss
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$2" "$3" "$4" "$5" "$6" "$7" "$8" >> "$1"
}

# Materialize the structured execution schedule from plan.json (compile_plan + lanes).
# Uses ASCII unit separator (0x1f) because it is non-whitespace for bash IFS, so
# empty fields never collapse and spaces inside commands/reasons are preserved.
if ! python3 - "${RUN_DIR}/plan.json" "${SCHEDULE_DIR}" <<'PYEOF'
import json
import os
import sys

plan_path, out_dir = sys.argv[1], sys.argv[2]
with open(plan_path, encoding="utf-8") as handle:
    plan = json.load(handle)

SEP = "\x1f"


def clean(value, fallback="-"):
    if value is None or value == "":
        return fallback
    return str(value).replace("\r", " ").replace("\n", " ").replace(SEP, " ")


compile_plan = plan.get("compile_plan") or []
gate_to_compile_group = {}
with open(os.path.join(out_dir, "compile_plan.tsv"), "w", encoding="utf-8") as cp_out:
    for idx, group in enumerate(compile_plan, start=1):
        group_name = clean(group.get("group"), f"group-{idx}")
        cmd = clean(group.get("command"), "")
        if not cmd:
            continue
        cp_out.write(SEP.join([f"{idx:04d}", group_name, cmd]) + "\n")
        for gate_name in group.get("gates") or []:
            gate_to_compile_group[gate_name] = group_name

# Group -> gates map for the --only-gates selection (HSP-392): a compile
# group only runs when one of its gates is in the selection.
with open(os.path.join(out_dir, "compile_plan_groups.tsv"), "w", encoding="utf-8") as grp_out:
    for idx, group in enumerate(compile_plan, start=1):
        group_name = clean(group.get("group"), f"group-{idx}")
        for gate_name in group.get("gates") or []:
            grp_out.write(group_name + "\t" + clean(gate_name, "-") + "\n")

gates = plan.get("gates") or []
gates_by_name = {}
gate_order = {}
for idx, gate in enumerate(gates, start=1):
    name = gate["gate"]
    gates_by_name[name] = gate
    gate_order[name] = idx

lanes = plan.get("lanes")
assigned = set()
parallel_rows = []
serial_rows = []


def format_gate_row(gate_name):
    gate = gates_by_name[gate_name]
    idx = gate_order[gate_name]
    effective_compile_group = gate_to_compile_group.get(gate_name)
    return SEP.join(
        [
            f"{idx:04d}",
            clean(gate_name),
            clean(gate.get("kind"), "test"),
            clean(gate.get("package"), "-"),
            clean(effective_compile_group, "-"),
            clean(gate.get("test_threads"), "-"),
            clean(gate.get("command"), ""),
            clean(gate.get("reason"), "-"),
        ]
    )


if isinstance(lanes, dict) and ("parallel_isolated" in lanes or "serial_exclusive" in lanes):
    for gate_name in lanes.get("parallel_isolated") or []:
        if gate_name in gates_by_name and gate_name not in assigned:
            parallel_rows.append(format_gate_row(gate_name))
            assigned.add(gate_name)
    for gate_name in lanes.get("serial_exclusive") or []:
        if gate_name in gates_by_name and gate_name not in assigned:
            serial_rows.append(format_gate_row(gate_name))
            assigned.add(gate_name)

# Fail-closed fallback: any gate not explicitly placed in a lane runs serially.
for gate in gates:
    gate_name = gate["gate"]
    if gate_name not in assigned:
        serial_rows.append(format_gate_row(gate_name))
        assigned.add(gate_name)

with open(os.path.join(out_dir, "parallel_isolated.tsv"), "w", encoding="utf-8") as par_out:
    for row in parallel_rows:
        par_out.write(row + "\n")

with open(os.path.join(out_dir, "serial_exclusive.tsv"), "w", encoding="utf-8") as ser_out:
    for row in serial_rows:
        ser_out.write(row + "\n")
PYEOF
then
    echo "no se pudo leer el schedule de ${RUN_DIR}/plan.json" >&2
    exit 1
fi

# Runs one measured step and sets STEP_EXIT, STEP_MS, STEP_USER, STEP_SYS,
# STEP_RSS. The step runs under `bounded` when limits apply, with the GNU time
# wrapper INSIDE the bound so the rusage covers the real process tree.
run_step() {
    local command="$1" log="$2"
    local usage="${log}.${BASHPID:-$$}.usage" start end step_pid
    local reg_pgid reg_role group_leader group_safe
    local -a wrapper=()
    : > "${usage}"
    if [ "${HAVE_TIME}" = "1" ]; then
        wrapper=(/usr/bin/time -o "${usage}" -f '%U %S %M')
    fi

    start="$(now_ms)"
    if [ "${BUDGET_ACTIVE}" = "1" ]; then
        # Paso cercado (HSP-392 + HSP-397): se registra el GRUPO del paso
        # POR ROL (fichero <pgid>.step) con el token de identidad de su
        # lider. El pgid se DEDUCE del contexto de lanzamiento, sin
        # carrera: en el shell principal con `set -m` el paso arranca en
        # un grupo nuevo cuyo lider es el propio paso (pgid == pid); en
        # el subshell worker de la lane paralela NO hay job control
        # (bash 5.3: hereda el grupo del worker, y el worker SI es lider
        # de su grupo), asi que el pgid del paso es el BASHPID del
        # worker. La lectura de ps despues del lanzamiento queda solo
        # como comprobacion cruzada: corrige el registro si el grupo
        # observado difiere, sin abrir una ventana sin registro.
        reg_role="step"
        if [ "${BASHPID}" = "$$" ]; then
            group_safe=1
        else
            group_safe=0
        fi
        if [ "${USE_BOUNDED}" = "1" ]; then
            bounded "${wrapper[@]}" bash -c "${command}" > "${log}" 2>&1 &
        else
            "${wrapper[@]}" bash -c "${command}" > "${log}" 2>&1 &
        fi
        step_pid=$!
        if [ "${group_safe}" = "1" ]; then
            reg_pgid="${step_pid}"
            group_leader="${step_pid}"
        else
            reg_pgid="${BASHPID}"
            group_leader="${BASHPID}"
        fi
        register_group "${reg_pgid}" "${reg_role}" "${group_leader}"
        align_step_registration "${step_pid}" "${reg_pgid}" "${reg_role}"
        # Ventana lanzamiento->registro acotada (HSP-397): si el presupuesto
        # expiro antes de este registro, el vigilante ya paso de largo. El
        # paso se cancela a si mismo aqui. Desde el shell principal el paso
        # lidera su propio grupo: se senala el grupo. Desde el subshell
        # worker el grupo es el del propio worker: se senala solo el paso
        # y el worker deja la marca NOT_RUN.
        if budget_expired; then
            if [ "${group_safe}" = "1" ]; then
                kill -TERM -- "-${reg_pgid}" 2>/dev/null || true
            else
                kill -TERM "${step_pid}" 2>/dev/null || true
            fi
        fi
        if wait "${step_pid}" 2>/dev/null; then STEP_EXIT=0; else STEP_EXIT=$?; fi
        unregister_group "${reg_pgid}" "${reg_role}"
    elif [ "${USE_BOUNDED}" = "1" ]; then
        bounded "${wrapper[@]}" bash -c "${command}" > "${log}" 2>&1 && STEP_EXIT=0 || STEP_EXIT=$?
    else
        "${wrapper[@]}" bash -c "${command}" > "${log}" 2>&1 && STEP_EXIT=0 || STEP_EXIT=$?
    fi
    end="$(now_ms)"
    STEP_MS=$(( end - start ))

    STEP_USER="UNKNOWN"
    STEP_SYS="UNKNOWN"
    STEP_RSS="UNKNOWN"
    if [ "${HAVE_TIME}" = "1" ]; then
        local line user sys rss
        line="$(tail -n 1 "${usage}" 2>/dev/null || true)"
        if [[ "${line}" =~ ^([0-9]+\.[0-9]+)\ ([0-9]+\.[0-9]+)\ ([0-9]+)$ ]]; then
            user="${BASH_REMATCH[1]}"
            sys="${BASH_REMATCH[2]}"
            rss="${BASH_REMATCH[3]}"
            STEP_USER="$(awk -v v="${user}" 'BEGIN { printf "%d", v * 1000 }')"
            STEP_SYS="$(awk -v v="${sys}" 'BEGIN { printf "%d", v * 1000 }')"
            STEP_RSS="${rss}"
        fi
    fi
    rm -f "${usage}"
}

# Parse the cargo test log into counts (passed/failed/ignored/markers) and
# one "IGNORED<TAB><test name>" per individually named ignored test. The
# counts only drive the coarse branches of the gate classification
# (contradiction, empty run); they NEVER decide a PASS: the planner's own
# parser sees every marker the log holds -- including leading whitespace
# this awk character class cannot match -- and its verdict accredits or
# refuses every executed summary.
detect_test_results() {
    local log="$1"
    awk '
        /test result:[[:space:]]+(ok|FAILED)\.[[:space:]]+[0-9]+[[:space:]]+passed;[[:space:]]+[0-9]+[[:space:]]+failed;[[:space:]]+[0-9]+[[:space:]]+ignored;/ {
            line = $0
            sub(/^.*test result:[[:space:]]+(ok|FAILED)\.[[:space:]]+/, "", line)
            p = line; sub(/[[:space:]]+passed;.*$/, "", p)
            sub(/^[0-9]+[[:space:]]+passed;[[:space:]]+/, "", line)
            f = line; sub(/[[:space:]]+failed;.*$/, "", f)
            sub(/^[0-9]+[[:space:]]+failed;[[:space:]]+/, "", line)
            i = line; sub(/[[:space:]]+ignored;.*$/, "", i)
            passed += p + 0
            failed += f + 0
            ignored += i + 0
        }
        /^[[:space:]]*test[[:space:]].*[[:space:]]\.\.\.[[:space:]]ignored([,[:space:]].*)?[[:space:]]*$/ {
            name = $0
            sub(/^[[:space:]]*test[[:space:]]+/, "", name)
            # Modern cargo appends the #[ignore] reason inline:
            # "test name ... ignored, <reason>".
            sub(/[[:space:]]*\.\.\.[[:space:]]ignored([,[:space:]].*)?[[:space:]]*$/, "", name)
            print "IGNORED\t" name
        }
        /^[[:space:]]*(NOT_RUN:|SKIPPED(:|[[:space:]]|$)|SKIP:)/ {
            markers += 1
            if (marker_line == "") {
                marker_line = $0
            }
        }
        END {
            printf "COUNTS\t%d\t%d\t%d\t%d\n", passed + 0, failed + 0, ignored + 0, markers + 0
        }
    ' "${log}" 2>/dev/null
}

# Classify the outcome of a cargo test gate from its log.
# Sets CLASS_STATUS and CLASS_NOTE. The guarantee of a mandatory gate is
# PASS only when tests executed AND every omission is declared optional by
# the toolchain (#[ignore] via the binary's --list, or a ```ignore doctest
# fence whose (file, line) matches the doctest name in the log). The
# planner's parser is the SINGLE source of truth for omissions: the awk
# scan above only counts summary lines, and a marker printed with leading
# whitespace its character class cannot match would otherwise slip past an
# awk-only decision. So every executed summary goes through
# check-omissions, and nothing accredits a PASS without its verdict.
classify_cargo_outcome() {
    local log="$1" gate="$2"
    local parsed line passed failed ignored markers
    CLASS_STATUS=""
    CLASS_NOTE=""
    parsed="$(detect_test_results "${log}")"
    passed=0; failed=0; ignored=0; markers=0
    line="$(printf '%s\n' "${parsed}" | awk -F'\t' '$1 == "COUNTS" {print $2"\t"$3"\t"$4"\t"$5}')"
    if [ -n "${line}" ]; then
        IFS=$'\t' read -r passed failed ignored markers <<< "${line}"
    fi
    if [ "${failed}" -gt 0 ]; then
        # A log claiming failures with exit code 0 is a contradiction:
        # fail closed, never accredited.
        CLASS_STATUS="FAIL"
        CLASS_NOTE="el log declara ${failed} fallos con salida 0; log: ${log}"
        return 0
    fi
    if [ "${passed}" -eq 0 ]; then
        if [ "${ignored}" -gt 0 ] || [ "${markers}" -gt 0 ]; then
            CLASS_STATUS="NOT_RUN"
            CLASS_NOTE="solo omitidas: ${ignored} ignoradas y ${markers} marcadores sin ningun test ejecutado; log: ${log}"
        else
            CLASS_STATUS="NOT_RUN"
            CLASS_NOTE="sin garantias ejecutadas: 0 passed; 0 failed; 0 ignored; log: ${log}"
        fi
        return 0
    fi
    # The summary is green and tests executed: whether the guarantee may be
    # accredited is the planner's verdict ALONE. Its parser sees every
    # marker the log holds (whitespace the awk character class misses
    # included), and only omissions the toolchain itself declares
    # (#[ignore] / doctest fences) are optional; anything else lands
    # NOT_RUN with the omission named in the note.
    local verdict undeclared declared_count
    if verdict="$(python3 "${PLANNER}" check-omissions \
            --plan "${RUN_DIR}/plan.json" \
            --root "${GIT_ROOT}" \
            --gate "${gate}" \
            --log "${log}" \
            --manifest "${SCHEDULE_DIR}/artifacts.tsv" \
            --metadata-cache "${RUN_DIR}/metadata.json")"; then
        declared_count="$(printf '%s\n' "${verdict}" | awk -F'\t' '$1 == "DECLARED" {print $2}')"
        CLASS_STATUS="PASS"
        CLASS_NOTE="log: ${log}; omitidas declaradas opcionales por el toolchain: ${declared_count:-0} (#[ignore]/valla doctest)"
    else
        undeclared="$(printf '%s\n' "${verdict}" | awk -F'\t' '$1 == "UNDECLARED" {print $2}' | paste -sd ';' -)"
        CLASS_STATUS="NOT_RUN"
        CLASS_NOTE="omisiones no declaradas en el plan (nunca son un pase): ${undeclared:-sin detalle}; log: ${log}"
    fi
    return 0
}

# A log declares a skip when it holds an explicit marker line. Exit 0 with
# such a line is a visible omission, never a PASS -- the same omission
# policy the full-mode classifier applies (HSP-495): cargo #[ignore]
# counts are the toolchain's optional omissions, but an explicit
# NOT_RUN/SKIPPED/SKIP marker downgrades even a mixed run.
log_declares_skip() {
    grep -Eq '^[[:space:]]*(NOT_RUN:|SKIPPED(:|[[:space:]]|$)|SKIP:)' "$1" 2>/dev/null
}

# Shared exit-77 policy for executed gates (HSP-505): the same split the
# full-mode classifier applies. A declared skip (explicit marker in the
# log) is NOT_RUN; a bare exit 77 means the environment prevented the
# attempt and is BLOCKED. Both refuse accreditation for a mandatory gate,
# but they keep different meanings in full and selective mode alike.
# Sets STATUS77 and NOTE77 for the log given as $1.
classify_exit77() {
    if log_declares_skip "$1"; then
        STATUS77="NOT_RUN"
        NOTE77="$(grep -m1 -E '^[[:space:]]*(NOT_RUN:|SKIPPED(:|[[:space:]]|$)|SKIP:)' "$1"); log: $1"
    else
        STATUS77="BLOCKED"
        NOTE77="BLOCKED: the gate exited 77 without declaring the skip; log: $1"
    fi
}

# Evaluate target-scoped precondition of a cargo test gate using the planner's
# declared target requirements. Never scans root tests/ for a non-root package
# or pure --lib target, and checks HODEI_REQUIRE_IT=1 from the environment
# rather than grepping source text.
# Sets PRECOND_STATUS to one of:
#   OK        nothing demands attention: compile, run, or reuse as usual
#   NOT_RUN   a required integration endpoint is absent without strict require-it
#   FAIL      a required integration endpoint is absent with HODEI_REQUIRE_IT=1
#             (or explicit strict_require_it)
# PRECOND_NOTE carries the reason either way.
cargo_precondition_status() {
    local gate="$1"
    local command="$2"
    PRECOND_STATUS="OK"
    PRECOND_NOTE=""
    case "${command}" in
        cargo\ test*)
            if declare -p PREFLIGHT_STATUS >/dev/null 2>&1 \
                && [[ "$(declare -p PREFLIGHT_STATUS 2>/dev/null)" == *"declare -A"* ]] \
                && [ -n "${PREFLIGHT_STATUS[${gate}]:-}" ] \
                && [ "${PREFLIGHT_CMD[${gate}]:-}" = "${command}" ]; then
                PRECOND_STATUS="${PREFLIGHT_STATUS[${gate}]}"
                PRECOND_NOTE="${PREFLIGHT_NOTE[${gate}]:-}"
                return 0
            fi
            local output key val
            local -a preflight_args=(
                "${PLANNER}" preflight
                --root "${GIT_ROOT}"
                --gate "${gate}"
                --command "${command}"
            )
            if [ -n "${RUN_DIR:-}" ] && [ -f "${RUN_DIR}/plan.json" ]; then
                preflight_args+=(--plan "${RUN_DIR}/plan.json")
            fi
            if [ -n "${RUN_DIR:-}" ]; then
                preflight_args+=(--metadata-cache "${RUN_DIR}/metadata.json")
            fi
            if output="$(python3 "${preflight_args[@]}" 2>/dev/null)"; then
                local seen_status=0
                while IFS=$'\t' read -r key val; do
                    case "${key}" in
                        STATUS) PRECOND_STATUS="${val:-OK}"; seen_status=1 ;;
                        NOTE) PRECOND_NOTE="${val:-}" ;;
                    esac
                done <<< "${output}"
                if [ "${seen_status}" -eq 0 ]; then
                    PRECOND_STATUS="NOT_RUN"
                    PRECOND_NOTE="la precondicion del gate no se pudo evaluar: el planificador no devolvio un veredicto"
                fi
            else
                # Fail closed: a precondition that could not be evaluated is
                # not an answer. Treating it as OK would compile and run a
                # gate whose guarantee was never checked, which is exactly
                # the false PASS this guard exists to prevent.
                PRECOND_STATUS="NOT_RUN"
                PRECOND_NOTE="la precondicion del gate no se pudo evaluar: el planificador fallo (log: ${log:-sin log})"
            fi
            ;;
    esac
}

# Phase 0: evaluate target-scoped preconditions BEFORE compiling any group.
# Populates PREFLIGHT_STATUS/PREFLIGHT_NOTE/PREFLIGHT_CMD and filters
# compile_plan.tsv so groups with no runnable gates are not compiled at all.
run_preflight() {
    local preflight_tsv="${SCHEDULE_DIR}/preflight.tsv"
    local -a pf_args=(
        "${PLANNER}" preflight-plan
        --plan "${RUN_DIR}/plan.json"
        --root "${GIT_ROOT}"
        --metadata-cache "${RUN_DIR}/metadata.json"
        --out "${preflight_tsv}"
        --compile-out "${SCHEDULE_DIR}/compile_plan.tsv"
    )
    if [ -n "${ONLY_GATES}" ]; then
        pf_args+=(--only-gates "${ONLY_GATES}")
    fi
    if python3 "${pf_args[@]}"; then
        local pf_gate pf_status pf_note pf_cmd
        while IFS=$'\x1f' read -r pf_gate pf_status pf_note pf_cmd; do
            [ -n "${pf_gate}" ] || continue
            PREFLIGHT_STATUS["${pf_gate}"]="${pf_status:-OK}"
            PREFLIGHT_NOTE["${pf_gate}"]="${pf_note:-}"
            PREFLIGHT_CMD["${pf_gate}"]="${pf_cmd:-}"
        done < "${preflight_tsv}"
    else
        # Fail closed: without a preflight verdict no group may be compiled
        # and no gate may be credited. A missing evaluation is not an OK.
        PREFLIGHT_FAILED=1
        echo "aviso: no se pudo evaluar el preflight previo a la compilacion: no se compila ni se acredita ningun gate" >&2
    fi
}

# Phase 1: execute grouped compile_plan steps once before any test lane runs.
run_compile_plan() {
    local -a cp_rows=()
    local row
    while IFS= read -r row; do
        [ -n "${row}" ] || continue
        cp_rows+=("${row}")
    done < "${SCHEDULE_DIR}/compile_plan.tsv"

    if [ "${#cp_rows[@]}" -eq 0 ]; then
        return 0
    fi

    echo "── compile_plan ──"
    local cp_idx group command preflight_action safe_group compile_key compile_log result_file phase_file status_file status note
    for row in "${cp_rows[@]}"; do
        preflight_action="RUN"
        IFS=$'\x1f' read -r cp_idx group command preflight_action <<< "${row}"
        safe_group="$(sanitize_key "${group}")"
        compile_key="compile_plan:${group}"
        compile_log="${RUN_DIR}/logs/compile_plan_${safe_group}.log"
        result_file="${RESULTS_DIR}/0000_${cp_idx}_compile_${safe_group}.tsv"
        phase_file="${PHASES_DIR}/0000_${cp_idx}_compile_${safe_group}.tsv"
        status_file="${COMPILE_STATUS_DIR}/${safe_group}.tsv"

        echo "── ${compile_key} ──"
        echo "  ${command}"

        if [ -n "${ONLY_GATES}" ] && ! group_has_selected_gate "${group}"; then
            write_result_file "${result_file}" "${compile_key}" "NOT_RUN" 0 0 \
                "sin gates en la seleccion --only-gates"
            append_phase_file "${phase_file}" "${compile_key}" compile NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
            printf '  %-28s %-8s %s\n' "${compile_key}" "NOT_RUN" "fuera de la seleccion --only-gates"
            continue
        fi
        if [ "${PREFLIGHT_FAILED}" -eq 1 ]; then
            write_result_file "${result_file}" "${compile_key}" "NOT_RUN" 0 0 \
                "omitido: el preflight previo a la compilacion no se pudo evaluar"
            append_phase_file "${phase_file}" "${compile_key}" compile NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
            printf '%s\x1f%s\x1f%s\x1f%s\n' "NOT_RUN" "0" "0" "" > "${status_file}"
            printf '  %-28s %-8s %s\n' "${compile_key}" "NOT_RUN" "omitido (preflight no evaluable)"
            continue
        fi
        if [ "${preflight_action}" = "SKIP_PREFLIGHT" ]; then
            write_result_file "${result_file}" "${compile_key}" "NOT_RUN" 0 0 \
                "omitido tras preflight: ningun gate ejecutable en el grupo"
            append_phase_file "${phase_file}" "${compile_key}" compile NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
            printf '%s\x1f%s\x1f%s\x1f%s\n' "NOT_RUN" "0" "0" "" > "${status_file}"
            printf '  %-28s %-8s %s\n' "${compile_key}" "NOT_RUN" "omitido tras preflight (sin gates ejecutables)"
            continue
        fi
        if budget_expired; then
            write_result_file "${result_file}" "${compile_key}" "NOT_RUN" 0 0 \
                "presupuesto agotado: el paso de compilacion no llego a ejecutarse"
            append_phase_file "${phase_file}" "${compile_key}" compile NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
            printf '  %-28s %-8s %s\n' "${compile_key}" "NOT_RUN" "presupuesto agotado"
            continue
        fi

        run_step "${command}" "${compile_log}"

        if [ "${STEP_EXIT}" -eq 0 ]; then
            status="PASS"
            note="log: ${compile_log}"
        elif budget_expired; then
            status="NOT_RUN"
            note="cancelado por presupuesto agotado (fencing de grupos propios); codigo de salida ${STEP_EXIT}; log: ${compile_log}"
        else
            status="FAIL"
            note="codigo de salida ${STEP_EXIT}; log: ${compile_log}"
        fi

        append_phase_file "${phase_file}" "${compile_key}" compile "${status}" \
            "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
        write_result_file "${result_file}" "${compile_key}" "${status}" "${STEP_MS}" "${STEP_EXIT}" "${note}"
        printf '%s\x1f%s\x1f%s\x1f%s\n' "${status}" "${STEP_EXIT}" "${STEP_MS}" "${compile_log}" > "${status_file}"

        printf '  %-28s %-8s %s ms\n' "${compile_key}" "${status}" "${STEP_MS}"
        if [ "${status}" = "FAIL" ]; then
            tail -n 20 "${compile_log}" >&2 || true
        fi
    done
}

run_gate() {
    local idx="$1" gate="$2" kind="$3" package="$4" compile_group="$5" test_threads="$6" command="$7" reason="$8" lane="$9"
    local safe_gate
    safe_gate="$(printf '%s' "${gate}" | tr ':' '_')"
    local log="${RUN_DIR}/logs/${safe_gate}.log"
    local result_file="${RESULTS_DIR}/${idx}_${safe_gate}.tsv"
    local phase_file="${PHASES_DIR}/${idx}_${safe_gate}.tsv"
    local status exit_code note duration skip_reason

    # Un gate que no se puede ejecutar NO es un gate que ha pasado: se
    # declara NOT_RUN, con el motivo, y el informe lo dira.
    note=""
    case "${kind}" in
        openapi)
            if [ ! -f "${GIT_ROOT}/scripts/check-openapi.sh" ]; then
                write_result_file "${result_file}" "${gate}" "NOT_RUN" 0 0 "falta scripts/check-openapi.sh"
                printf '  %-28s %-8s %s\n' "${gate}" "NOT_RUN" "falta scripts/check-openapi.sh"
                return 0
            fi
            ;;
        compose)
            if [ ! -f "${GIT_ROOT}/scripts/compose-smoke.sh" ]; then
                write_result_file "${result_file}" "${gate}" "NOT_RUN" 0 0 "falta scripts/compose-smoke.sh"
                printf '  %-28s %-8s %s\n' "${gate}" "NOT_RUN" "falta scripts/compose-smoke.sh"
                return 0
            fi
            ;;
        helm)
            if [ ! -f "${GIT_ROOT}/scripts/test-helm-chart.sh" ]; then
                write_result_file "${result_file}" "${gate}" "NOT_RUN" 0 0 "falta scripts/test-helm-chart.sh"
                printf '  %-28s %-8s %s\n' "${gate}" "NOT_RUN" "falta scripts/test-helm-chart.sh"
                return 0
            fi
            ;;
        installer)
            if ! command -v gpg >/dev/null 2>&1; then
                write_result_file "${result_file}" "${gate}" "NOT_RUN" 0 77 "gpg no esta disponible"
                append_phase_file "${phase_file}" "${gate}" execution NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
                printf '  %-28s %-8s %s\n' "${gate}" "NOT_RUN" "gpg no esta disponible"
                return 0
            fi
            ;;
        frontend)
            if [ ! -f "${GIT_ROOT}/frontend/package.json" ]; then
                write_result_file "${result_file}" "${gate}" "NOT_RUN" 0 0 "no hay frontend/package.json"
                printf '  %-28s %-8s %s\n' "${gate}" "NOT_RUN" "no hay frontend/package.json"
                return 0
            fi
            if [ ! -d "${GIT_ROOT}/frontend/node_modules" ]; then
                write_result_file "${result_file}" "${gate}" "NOT_RUN" 0 0 "las dependencias del frontend no estan instaladas (npm ci)"
                printf '  %-28s %-8s %s\n' "${gate}" "NOT_RUN" "las dependencias del frontend no estan instaladas (npm ci)"
                return 0
            fi
            ;;
    esac

    # The v4 durable reservation covers both execution and reuse. UNKNOWN
    # blocks only this guarantee; another gate may still execute normally.
    if [ "${RECEIPT_DECISION[${gate}]:-blocked}" = "blocked" ]; then
        write_result_file "${result_file}" "${gate}" "NOT_RUN" 0 77 "v4: operacion activa o incierta"
        append_phase_file "${phase_file}" "${gate}" execution NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
        return 0
    fi

    # Precondition FIRST: a check the suite would skip itself over (or an
    # unsatisfied require-it demand) is evaluated BEFORE consuming the
    # receipt or executing the command — neither path may miss it.
    cargo_precondition_status "${gate}" "${command}"
    if [ "${PRECOND_STATUS}" != "OK" ]; then
        if [ "${PRECOND_STATUS}" = "FAIL" ]; then
            write_result_file "${result_file}" "${gate}" "FAIL" 0 1 "${PRECOND_NOTE}; log: ${log}"
            append_phase_file "${phase_file}" "${gate}" execution FAIL 0 UNKNOWN UNKNOWN UNKNOWN
            printf '  %-28s %-8s %s\n' "${gate}" "FAIL" "${PRECOND_NOTE}"
            return 0
        fi
        write_result_file "${result_file}" "${gate}" "NOT_RUN" 0 77 "${PRECOND_NOTE}"
        append_phase_file "${phase_file}" "${gate}" execution NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
        printf '  %-28s %-8s %s\n' "${gate}" "NOT_RUN" "${PRECOND_NOTE}"
        echo "  ${PRECOND_NOTE}" >&2
        return 0
    fi

    echo "── ${gate} [${lane}] ──"
    echo "  porque ${reason}"
    echo "  ${command}"

    duration=0
    exit_code=0
    status=""

    # Receipt reuse for gates WITHOUT a compile group (fmt, clippy,
    # openapi, scripts, ...): their binding is purely file inputs, there is
    # no build freshness to prove. Cargo test gates check inside the
    # compile-PASS branch below, where the compile status of THIS run
    # guards the credit.
    if [ "${compile_group}" = "-" ] && [ "${RECEIPT_DECISION[${gate}]:-}" = "reuse" ]; then
        echo "  recibo valido: la garantia ya esta acreditada con las mismas entradas"
        write_receipt_result "${result_file}" "${phase_file}" "${gate}"
        return 0
    fi

    if [ "${compile_group}" != "-" ]; then
        # Precompiled via compile_plan: never re-run `cargo check` or
        # `cargo test --no-run` per gate. Fail closed if the compile_plan failed.
        local safe_group status_file cp_status cp_exit cp_ms cp_log exec_command
        safe_group="$(sanitize_key "${compile_group}")"
        status_file="${COMPILE_STATUS_DIR}/${safe_group}.tsv"
        cp_status="FAIL"
        cp_exit=1
        cp_ms=0
        cp_log=""
        if [ -f "${status_file}" ]; then
            IFS=$'\x1f' read -r cp_status cp_exit cp_ms cp_log < "${status_file}"
        fi

        if [ "${cp_status}" != "PASS" ]; then
            if [ -n "${cp_log}" ] && [ -f "${cp_log}" ]; then
                cp "${cp_log}" "${log}"
            else
                printf 'compile_plan:%s failed before gate execution\n' "${compile_group}" > "${log}"
            fi
            append_phase_file "${phase_file}" "${gate}" execution NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
            status="FAIL"
            exit_code="${cp_exit:-1}"
            duration=0
            note="fallo en compile_plan:${compile_group} (codigo de salida ${exit_code}); log: ${log}"
        else
            # Receipt reuse (HSP-398): the guarantee was accredited with the
            # same inputs and the same compiled artifact; do not pay it
            # again. The decision was computed AFTER this run's compile, so
            # the artifact freshness is proven for THIS run.
            if [ "${RECEIPT_DECISION[${gate}]:-}" = "reuse" ]; then
                echo "  recibo valido: la garantia ya esta acreditada con las mismas entradas"
                write_receipt_result "${result_file}" "${phase_file}" "${gate}"
                return 0
            fi
            exec_command="${command}"
            if [ "${lane}" = "serial_exclusive" ] && [ "${test_threads}" = "1" ] \
                && [ "${exec_command#cargo test }" != "${exec_command}" ] \
                && [[ "${exec_command}" != *"--test-threads"* ]]; then
                if [[ "${exec_command}" == *" -- "* ]]; then
                    exec_command="${exec_command} --test-threads=1"
                else
                    exec_command="${exec_command} -- --test-threads=1"
                fi
            fi
            # The captured output must include the stdout of PASSING tests:
            # without --show-output a test that prints a skip marker and
            # returns early leaves no marker in the log, and the false pass
            # below could not be noticed by anyone.
            if [ "${exec_command#cargo test }" != "${exec_command}" ] \
                && [[ "${exec_command}" != *"--show-output"* ]]; then
                if [[ "${exec_command}" == *" -- "* ]]; then
                    exec_command="${exec_command} --show-output"
                else
                    exec_command="${exec_command} -- --show-output"
                fi
            fi

            run_step "${exec_command}" "${log}"
            exit_code="${STEP_EXIT}"
            duration="${STEP_MS}"

            if [ "${exit_code}" -eq 0 ]; then
                classify_cargo_outcome "${log}" "${gate}"
                status="${CLASS_STATUS}"
                note="${CLASS_NOTE}"
                append_phase_file "${phase_file}" "${gate}" execution "${status}" \
                    "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
            elif [ "${exit_code}" -eq 77 ]; then
                classify_exit77 "${log}"
                status="${STATUS77}"
                note="${NOTE77}"
                append_phase_file "${phase_file}" "${gate}" execution "${status}" \
                    "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
            elif budget_expired; then
                status="NOT_RUN"
                note="cancelado por presupuesto agotado (fencing de grupos propios); codigo de salida ${exit_code}; log: ${log}"
                append_phase_file "${phase_file}" "${gate}" execution NOT_RUN \
                    "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
            else
                status="FAIL"
                note="codigo de salida ${exit_code}; log: ${log}"
                append_phase_file "${phase_file}" "${gate}" execution FAIL \
                    "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
            fi
        fi
    elif [ "${kind}" = "test" ] && [ "${command#cargo test}" != "${command}" ]; then
        # Legacy fallback when a plan has no compile_plan coverage for this test gate:
        # measure compile (`cargo check`), link (`cargo test --no-run`), and execution apart.
        local rest="${command#cargo test}"
        local compile_log="${log%.log}.compile.log"
        local link_log="${log%.log}.link.log"

        run_step "cargo check${rest} --tests" "${compile_log}"
        append_phase_file "${phase_file}" "${gate}" compile "$([ "${STEP_EXIT}" -eq 0 ] && echo PASS || echo FAIL)" \
            "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
        duration=$(( duration + STEP_MS ))
        exit_code="${STEP_EXIT}"
        if [ "${exit_code}" -ne 0 ]; then
            cp "${compile_log}" "${log}"
            append_phase_file "${phase_file}" "${gate}" link NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
            append_phase_file "${phase_file}" "${gate}" execution NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
        else
            run_step "cargo test${rest} --no-run" "${link_log}"
            append_phase_file "${phase_file}" "${gate}" link "$([ "${STEP_EXIT}" -eq 0 ] && echo PASS || echo FAIL)" \
                "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
            duration=$(( duration + STEP_MS ))
            exit_code="${STEP_EXIT}"
            if [ "${exit_code}" -ne 0 ]; then
                cp "${link_log}" "${log}"
                append_phase_file "${phase_file}" "${gate}" execution NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
            else
                local legacy_exec="${command}"
                # Same capture rule as the compile_plan path: the stdout of
                # passing tests must reach the log, or an early-exit skip
                # would leave no trace to classify.
                if [[ "${legacy_exec}" == *" -- "* ]]; then
                    legacy_exec="${legacy_exec} --show-output"
                else
                    legacy_exec="${legacy_exec} -- --show-output"
                fi
                run_step "${legacy_exec}" "${log}"
                duration=$(( duration + STEP_MS ))
                exit_code="${STEP_EXIT}"
                if [ "${exit_code}" -eq 0 ]; then
                    classify_cargo_outcome "${log}" "${gate}"
                    status="${CLASS_STATUS}"
                    note="${CLASS_NOTE}"
                    append_phase_file "${phase_file}" "${gate}" execution "${status}" \
                        "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
                elif [ "${exit_code}" -eq 77 ]; then
                    classify_exit77 "${log}"
                    status="${STATUS77}"
                    note="${NOTE77}"
                    append_phase_file "${phase_file}" "${gate}" execution "${status}" \
                        "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
                elif budget_expired; then
                    status="NOT_RUN"
                    note="cancelado por presupuesto agotado (fencing de grupos propios); codigo de salida ${exit_code}; log: ${log}"
                    append_phase_file "${phase_file}" "${gate}" execution NOT_RUN \
                        "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
                else
                    status="FAIL"
                    note="codigo de salida ${exit_code}; log: ${log}"
                    append_phase_file "${phase_file}" "${gate}" execution FAIL \
                        "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
                fi
            fi
        fi
    else
        local phase="execution"
        case "${kind}" in
            fmt|openapi) phase="setup" ;;
            clippy) phase="compile" ;;
        esac
        local execution_command="${command}"
        if [ "${kind}" = "frontend" ] && [ -n "${HODEI_TEST_COST_REPORTS_DIR:-}" ]; then
            # The pipeline's selective mode must not execute a frontend gate
            # against mutable host state. Receipt identity still uses the
            # planner's original command; only execution is sandboxed.
            local frontend_gate
            case "${gate}" in
                frontend) frontend_gate="unit" ;;
                frontend:type-check) frontend_gate="type-check" ;;
                *)
                    write_result_file "${result_file}" "${gate}" "NOT_RUN" 0 77 "unknown isolated frontend gate"
                    append_phase_file "${phase_file}" "${gate}" "${phase}" NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
                    return 0
                    ;;
            esac
            if [ ! -f "${SCRIPT_DIR}/test-cost-history.py" ]; then
                write_result_file "${result_file}" "${gate}" "NOT_RUN" 0 77 "frontend sandbox unavailable"
                append_phase_file "${phase_file}" "${gate}" "${phase}" NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
                return 0
            fi
            printf -v execution_command 'python3 %q frontend-sandbox --out-dir %q --gate %q' \
                "${SCRIPT_DIR}/test-cost-history.py" "${HISTORY_DIR}" "${frontend_gate}"
        fi
        run_step "${execution_command}" "${log}"
        exit_code="${STEP_EXIT}"
        duration="${STEP_MS}"
        if [ "${exit_code}" -eq 0 ] && log_declares_skip "${log}"; then
            # Exit 0 declaring SKIPPED/NOT_RUN is a visible omission,
            # never a PASS (HSP-495), matching the full-mode classifier.
            status="NOT_RUN"
            note="$(grep -m1 -E '^[[:space:]]*(NOT_RUN:|SKIPPED(:|[[:space:]]|$)|SKIP:)' "${log}"); log: ${log}"
            append_phase_file "${phase_file}" "${gate}" "${phase}" NOT_RUN "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
        elif [ "${exit_code}" -eq 0 ]; then
            status="PASS"
            note="log: ${log}"
            append_phase_file "${phase_file}" "${gate}" "${phase}" PASS "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
        elif [ "${exit_code}" -eq 77 ]; then
            # Exit 77 never accredits (HSP-273): declared skip is NOT_RUN,
            # a bare 77 is BLOCKED, exactly as in full mode (HSP-505).
            classify_exit77 "${log}"
            status="${STATUS77}"
            note="${NOTE77}"
            append_phase_file "${phase_file}" "${gate}" "${phase}" "${status}" "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
        elif budget_expired; then
            status="NOT_RUN"
            note="cancelado por presupuesto agotado (fencing de grupos propios); codigo de salida ${exit_code}; log: ${log}"
            append_phase_file "${phase_file}" "${gate}" "${phase}" NOT_RUN "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
        else
            status="FAIL"
            note="codigo de salida ${exit_code}; log: ${log}"
            append_phase_file "${phase_file}" "${gate}" "${phase}" FAIL "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
        fi
    fi

    if [ -z "${status}" ]; then
        if [ "${exit_code}" -eq 0 ] && log_declares_skip "${log}"; then
            status="NOT_RUN"
            note="$(grep -m1 -E '^[[:space:]]*(NOT_RUN:|SKIPPED(:|[[:space:]]|$)|SKIP:)' "${log}"); log: ${log}"
        elif [ "${exit_code}" -eq 0 ]; then
            status="PASS"
            note="log: ${log}"
        elif [ "${exit_code}" -eq 77 ]; then
            classify_exit77 "${log}"
            status="${STATUS77}"
            note="${NOTE77}"
        elif budget_expired; then
            status="NOT_RUN"
            note="cancelado por presupuesto agotado (fencing de grupos propios); codigo de salida ${exit_code}; log: ${log}"
        else
            status="FAIL"
            note="codigo de salida ${exit_code}; log: ${log}"
        fi
    fi

    write_result_file "${result_file}" "${gate}" "${status}" "${duration}" "${exit_code}" "${note}"
    printf '  %-28s %-8s %s ms\n' "${gate}" "${status}" "${duration}"
    if [ "${status}" = "NOT_RUN" ] || [ "${status}" = "BLOCKED" ]; then
        echo "  ${note}" >&2
    fi

    if [ "${status}" = "FAIL" ]; then
        tail -n 20 "${log}" >&2 || true
    fi
}

# Phase 2: execute isolated gates with bounded parallelism (MAX_JOBS).
# Each worker writes exclusively to its own per-gate result/phase/log/output files
# so concurrent workers never contend on shared TSV files.
run_parallel_lane() {
    local -a rows=()
    local row
    while IFS= read -r row; do
        [ -n "${row}" ] || continue
        rows+=("${row}")
    done < "${SCHEDULE_DIR}/parallel_isolated.tsv"

    if [ "${#rows[@]}" -eq 0 ]; then
        return 0
    fi

    echo "── lane: parallel_isolated (max ${MAX_JOBS} jobs) ──"
    local -a active_pids=()
    local -a all_pids=()
    local -a worker_gates=()
    local -a worker_idxs=()
    local -a worker_results=()
    local -a worker_outs=()
    local -a worker_errs=()
    local idx gate kind package compile_group test_threads command reason safe_gate out_file err_file res_file pid p
    local -a next_pids=()

    for row in "${rows[@]}"; do
        IFS=$'\x1f' read -r idx gate kind package compile_group test_threads command reason <<< "${row}"
        safe_gate="$(printf '%s' "${gate}" | tr ':' '_')"
        out_file="${OUTPUT_DIR}/${idx}_${safe_gate}.out"
        err_file="${OUTPUT_DIR}/${idx}_${safe_gate}.err"
        res_file="${RESULTS_DIR}/${idx}_${safe_gate}.tsv"

        if [ -n "${ONLY_GATES}" ] && [ -z "${ONLY_GATES_SET[${gate}]:-}" ]; then
            # Composicion (HSP-398): lo fuera de la seleccion se acredita
            # con su recibo si este run puede probar su frescura; si no,
            # queda NOT_RUN: una corrida parcial nunca es verde entera.
            if receipt_credit_ok "${gate}" "${compile_group}"; then
                write_receipt_result "${res_file}" "${PHASES_DIR}/${idx}_${safe_gate}.tsv" "${gate}"
                continue
            fi
            write_result_file "${res_file}" "${gate}" "NOT_RUN" 0 0 \
                "fuera de la seleccion --only-gates y sin recibo valido (reevaluacion incompleta)"
            append_phase_file "${PHASES_DIR}/${idx}_${safe_gate}.tsv" "${gate}" execution NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
            printf '  %-28s %-8s %s\n' "${gate}" "NOT_RUN" "fuera de la seleccion --only-gates"
            continue
        fi
        if budget_expired; then
            write_result_file "${res_file}" "${gate}" "NOT_RUN" 0 0 \
                "presupuesto agotado: cancelado con fencing de grupos propios antes de ejecutarse"
            append_phase_file "${PHASES_DIR}/${idx}_${safe_gate}.tsv" "${gate}" execution NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
            printf '  %-28s %-8s %s\n' "${gate}" "NOT_RUN" "presupuesto agotado"
            continue
        fi

        while [ "${#active_pids[@]}" -ge "${MAX_JOBS}" ]; do
            wait -n 2>/dev/null || true
            next_pids=()
            for p in "${active_pids[@]}"; do
                if kill -0 "${p}" 2>/dev/null; then
                    next_pids+=("${p}")
                fi
            done
            active_pids=("${next_pids[@]}")
            if [ "${#active_pids[@]}" -ge "${MAX_JOBS}" ]; then
                wait "${active_pids[0]}" 2>/dev/null || true
                active_pids=("${active_pids[@]:1}")
            fi
        done

        (
            run_gate "${idx}" "${gate}" "${kind}" "${package}" "${compile_group}" \
                "${test_threads}" "${command}" "${reason}" "parallel_isolated"
        ) < /dev/null > "${out_file}" 2> "${err_file}" &
        pid=$!
        # El fencing de esta lane (HSP-392) vive en el GRUPO del worker: con
        # el `set -m` del presupuesto, este subshell SI es lider de su grupo
        # (pgid == pid) y contiene al paso y todo su arbol; el paso interior
        # no es lider. El registro es POR ROL (HSP-397 F13): el worker
        # registra <pgid>.worker y el paso, dentro, <pgid>.step; el
        # unregister del paso no borra el del worker, asi que un presupuesto
        # que expira despues de terminar un paso todavia alcanza al worker
        # vivo. Solo con presupuesto: sin el no hay vigilante ni registro.
        if [ "${BUDGET_ACTIVE}" = "1" ]; then
            register_group "${pid}" "worker" "${pid}"
            # Ventana lanzamiento->registro acotada (HSP-397): si el
            # presupuesto expiro entre el lanzamiento y este registro, el
            # vigilante ya paso de largo; se cancela aqui mismo. El grupo
            # del worker no contiene a este shell: la senal de grupo es
            # segura.
            if budget_expired; then
                kill -TERM -- "-${pid}" 2>/dev/null || true
            fi
        fi
        active_pids+=("${pid}")
        all_pids+=("${pid}")
        worker_gates+=("${gate}")
        worker_idxs+=("${idx}")
        worker_results+=("${res_file}")
        worker_outs+=("${out_file}")
        worker_errs+=("${err_file}")
    done

    local i worker_rc safe_gate
    for i in "${!all_pids[@]}"; do
        worker_rc=0
        wait "${all_pids[$i]}" || worker_rc=$?
        if [ "${BUDGET_ACTIVE}" = "1" ]; then
            unregister_group "${all_pids[$i]}" "worker"
        fi
        if [ -s "${worker_outs[$i]}" ]; then
            cat "${worker_outs[$i]}"
        fi
        if [ -s "${worker_errs[$i]}" ]; then
            cat "${worker_errs[$i]}" >&2
        fi
        # Fail-closed guard if a background worker died before writing its
        # result. If the budget did it (fencing of the worker group), the
        # honest label is NOT_RUN: a cancellation is not a failure.
        if [ ! -s "${worker_results[$i]}" ]; then
            if budget_expired; then
                safe_gate="$(printf '%s' "${worker_gates[$i]}" | tr ':' '_')"
                write_result_file "${worker_results[$i]}" "${worker_gates[$i]}" "NOT_RUN" 0 "${worker_rc:-1}" \
                    "cancelado por presupuesto agotado (fencing del grupo del worker); codigo de salida ${worker_rc:-1}"
                append_phase_file "${PHASES_DIR}/${worker_idxs[$i]}_${safe_gate}.tsv" \
                    "${worker_gates[$i]}" execution NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
                printf '  %-28s %-8s %s\n' "${worker_gates[$i]}" "NOT_RUN" "presupuesto agotado (worker cancelado)"
            else
                write_result_file "${worker_results[$i]}" "${worker_gates[$i]}" "FAIL" 0 "${worker_rc:-1}" \
                    "worker paralelo termino inesperadamente (codigo ${worker_rc:-1})"
            fi
        fi
    done
}

# Phase 3: execute exclusive gates strictly serially (1 at a time).
run_serial_lane() {
    local -a rows=()
    local row
    while IFS= read -r row; do
        [ -n "${row}" ] || continue
        rows+=("${row}")
    done < "${SCHEDULE_DIR}/serial_exclusive.tsv"

    if [ "${#rows[@]}" -eq 0 ]; then
        return 0
    fi

    echo "── lane: serial_exclusive (1 a la vez) ──"
    local idx gate kind package compile_group test_threads command reason
    for row in "${rows[@]}"; do
        IFS=$'\x1f' read -r idx gate kind package compile_group test_threads command reason <<< "${row}"
        safe_gate="$(printf '%s' "${gate}" | tr ':' '_')"
        if [ -n "${ONLY_GATES}" ] && [ -z "${ONLY_GATES_SET[${gate}]:-}" ]; then
            # Composicion (HSP-398): igual que en la lane paralela, el
            # credito por recibo exige frescura probada en ESTA corrida.
            if receipt_credit_ok "${gate}" "${compile_group}"; then
                write_receipt_result "${RESULTS_DIR}/${idx}_${safe_gate}.tsv" "${PHASES_DIR}/${idx}_${safe_gate}.tsv" "${gate}"
                continue
            fi
            write_result_file "${RESULTS_DIR}/${idx}_${safe_gate}.tsv" "${gate}" "NOT_RUN" 0 0 \
                "fuera de la seleccion --only-gates y sin recibo valido (reevaluacion incompleta)"
            append_phase_file "${PHASES_DIR}/${idx}_${safe_gate}.tsv" "${gate}" execution NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
            printf '  %-28s %-8s %s\n' "${gate}" "NOT_RUN" "fuera de la seleccion --only-gates"
            continue
        fi
        if budget_expired; then
            write_result_file "${RESULTS_DIR}/${idx}_${safe_gate}.tsv" "${gate}" "NOT_RUN" 0 0 \
                "presupuesto agotado: cancelado con fencing de grupos propios antes de ejecutarse"
            append_phase_file "${PHASES_DIR}/${idx}_${safe_gate}.tsv" "${gate}" execution NOT_RUN 0 UNKNOWN UNKNOWN UNKNOWN
            printf '  %-28s %-8s %s\n' "${gate}" "NOT_RUN" "presupuesto agotado"
            continue
        fi
        run_gate "${idx}" "${gate}" "${kind}" "${package}" "${compile_group}" \
            "${test_threads}" "${command}" "${reason}" "serial_exclusive"
    done
}

consolidate_tsv_dir() {
    local src_dir="$1" dest_file="$2"
    : > "${dest_file}"
    local -a files=()
    local file
    while IFS= read -r file; do
        [ -n "${file}" ] || continue
        files+=("${file}")
    done < <(LC_ALL=C find "${src_dir}" -maxdepth 1 -type f -name '*.tsv' | LC_ALL=C sort)
    if [ "${#files[@]}" -gt 0 ]; then
        cat "${files[@]}" > "${dest_file}"
    fi
}

echo "── ejecucion ──"
RUN_START_MS="$(now_ms)"
# El estado de una corrida anterior no puede envenenar esta: el registro y
# el flag de agotamiento viven dentro de RUN_DIR, que se limpio al empezar
# esta corrida (HSP-397 F12).
rm -f "${EXPIRED_FLAG}"
rm -rf "${WORKERS_DIR}"
if [ "${BUDGET_SECONDS}" -gt 0 ]; then
    BUDGET_ACTIVE=1
    set -m
    mkdir -p "${WORKERS_DIR}"
    budget_watchdog "$(( RUN_START_MS + BUDGET_SECONDS * 1000 ))" &
    WATCHDOG_PID=$!
    # TERM/INT cancelan los DESCENDIENTES propios registrados (HSP-397):
    # las senales convierten en exit, el trap de EXIT mata primero al
    # vigilante y luego senala, con re-verificacion de identidad, todos los
    # grupos registrados (gracia breve y KILL a lo que siga). Sin
    # presupuesto no hay registro ni grupos propios y los pasos corren como
    # comandos asincronos de un bash sin job control: por semantica de bash
    # IGNORAN SIGINT por herencia (ni un INT solo al pid ni el Ctrl-C de
    # terminal les llega; demostrado en la evidencia de HSP-397), y solo un
    # TERM/KILL dirigido a sus pids o grupos los alcanzaria. Limite
    # declarado en docs/ci-strategy.md.
    trap 'trap - TERM INT; kill "${WATCHDOG_PID}" 2>/dev/null || true; signal_registered_groups "-TERM"; sleep 2; signal_registered_groups "-KILL"; rm -rf "${WORKERS_DIR}"; rm -f "${EXPIRED_FLAG}"' EXIT
    trap 'exit 143' TERM
    trap 'exit 130' INT
    echo "  presupuesto: ${BUDGET_SECONDS} s de pared; al agotarse se paran solo los grupos propios (fencing)"
fi
run_preflight
run_compile_plan

# ───────── manifiesto de artefactos y decisiones de recibo (HSP-398) ─────────
#
# El paso de compilacion ahora corre con --message-format=json: su log trae
# un mensaje `compiler-artifact` por unidad, TAMBIEN para unidades fresh,
# con la ruta del ejecutable. Este manifiesto ata cada recibo al SHA del
# artefacto compilado de ESTA corrida: es lo que prueba (o refuta) la
# frescura del artefacto contra el que el recibo se grabo. Solo se
# manifiestan grupos cuya compilacion paso en esta corrida.
if ! python3 - "${SCHEDULE_DIR}" "${COMPILE_STATUS_DIR}" <<'PYMANIFEST'
import hashlib
import json
import os
import sys

schedule_dir, status_dir = sys.argv[1], sys.argv[2]
out_path = os.path.join(schedule_dir, "artifacts.tsv")


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 16), b""):
            digest.update(chunk)
    return digest.hexdigest()


rows = []
for name in sorted(os.listdir(status_dir)):
    if not name.endswith(".tsv"):
        continue
    status_file = os.path.join(status_dir, name)
    with open(status_file, encoding="utf-8") as handle:
        fields = handle.read().rstrip("\n").split("\x1f")
    if not fields or fields[0] != "PASS":
        continue
    group = name[:-len(".tsv")]
    log_path = fields[3] if len(fields) > 3 else ""
    if not log_path or not os.path.exists(log_path):
        continue
    seen = set()
    with open(log_path, encoding="utf-8", errors="replace") as handle:
        for line in handle:
            line = line.strip()
            if not line.startswith("{"):
                continue
            try:
                message = json.loads(line)
            except json.JSONDecodeError:
                continue
            if message.get("reason") != "compiler-artifact":
                continue
            executable = message.get("executable")
            profile = message.get("profile") or {}
            if not executable or not profile.get("test"):
                continue
            package_id = str(message.get("package_id") or "")
            package = package_id.split("#")[0].rsplit("/", 1)[-1]
            key = (package, executable)
            if key in seen or not os.path.isfile(executable):
                continue
            seen.add(key)
            target = str((message.get("target") or {}).get("name") or "-")
            rows.append("\t".join([group, package, target, executable, sha256_file(executable)]))

with open(out_path, "w", encoding="utf-8") as out:
    for row in rows:
        out.write(row + "\n")
PYMANIFEST
then
    echo "aviso: no se pudo construir el manifiesto de artefactos; los recibos quedan sin validar en esta corrida (el veredicto no cambia)" >&2
    : > "${SCHEDULE_DIR}/artifacts.tsv"
fi

# Las decisiones de recibo se computan DESPUES de compilar y ANTES de las
# lanes: un recibo solo se reutiliza cuando el manifiesto de ESTA corrida
# prueba que el artefacto es el mismo contra el que el recibo se grabo.
if python3 "${PLANNER}" receipts-v4-check \
    --plan "${RUN_DIR}/plan.json" \
    --root "${GIT_ROOT}" \
    --manifest "${SCHEDULE_DIR}/artifacts.tsv" \
    --store-dir "${RECEIPTS_STORE}" \
    --metadata-cache "${RUN_DIR}/metadata.json" \
    --out "${RUN_DIR}/receipts_decision.tsv"; then
    while IFS=$'\t' read -r rc_gate rc_decision rc_id rc_log _; do
        RECEIPT_DECISION["${rc_gate}"]="${rc_decision}"
        RECEIPT_ID["${rc_gate}"]="${rc_id}"
        RECEIPT_LOG["${rc_gate}"]="${rc_log}"
    done < "${RUN_DIR}/receipts_decision.tsv"
else
    echo "aviso: reserva v4 no disponible; gates sin reserva quedan NOT_RUN" >&2
    for blocked_gate in "${!RECEIPT_DECISION[@]}"; do RECEIPT_DECISION["${blocked_gate}"]=blocked; done
fi

run_parallel_lane
run_serial_lane
if [ "${BUDGET_ACTIVE}" = "1" ] && [ -n "${WATCHDOG_PID}" ]; then
    kill "${WATCHDOG_PID}" 2>/dev/null || true
    wait "${WATCHDOG_PID}" 2>/dev/null || true
fi
RUN_END_MS="$(now_ms)"
WALL_DURATION_MS=$(( RUN_END_MS - RUN_START_MS ))

consolidate_tsv_dir "${RESULTS_DIR}" "${RESULTS}"
consolidate_tsv_dir "${PHASES_DIR}" "${PHASES}"

# Finalize v4 capabilities before reporting: provisional PASS/RECEIPT is
# NOT_RUN unless its fencing generation and evidence can be committed.
if ! python3 "${PLANNER}" receipts-v4-record \
    --plan "${RUN_DIR}/plan.json" \
    --root "${GIT_ROOT}" \
    --results "${RESULTS}" \
    --decisions "${RUN_DIR}/receipts_decision.tsv" \
    --manifest "${SCHEDULE_DIR}/artifacts.tsv" \
    --store-dir "${RECEIPTS_STORE}" \
    --metadata-cache "${RUN_DIR}/metadata.json" \
    --run-id "${RUN_ID}" \
    --commit "${HEAD_COMMIT}"; then
    echo "aviso: finalizacion v4 incierta; PASS provisionales no acreditados" >&2
    python3 -I - "${RESULTS}" <<'PYV4'
import pathlib, sys
path = pathlib.Path(sys.argv[1])
rows = [line.split('\t') for line in path.read_text().splitlines()]
for row in rows:
    if len(row) >= 5 and row[1] in ('PASS', 'RECEIPT'):
        row[1:] = ['NOT_RUN', '0', '77', 'v4: finalizacion incierta']
path.write_text('\n'.join('\t'.join(row) for row in rows) + '\n')
PYV4
fi

report_rc=0
python3 "${PLANNER}" report \
    --plan "${RUN_DIR}/plan.json" \
    --results "${RESULTS}" \
    --phases "${PHASES}" \
    --wall-duration-ms "${WALL_DURATION_MS}" \
    --out "${REPORT_PATH}" \
    --mode run \
    --limits "${LIMITS}" \
    --effective-jobs "${MAX_JOBS}" \
    --cache-temperature "${HODEI_CACHE_TEMPERATURE:-unknown}" \
    --configuration "${HODEI_CONFIGURATION:-UNKNOWN}" || report_rc=$?
echo "── informe ──"
echo "  ${REPORT_PATH}"

# Register the run in the local cost history. The history is evidence, not a
# gate: a failed registration never changes the verdict, but it is NEVER
# silent -- the warning goes to stderr (HSP-290). The recorder only reads
# inputs under target/reports, so the report and the logs are staged there;
# the staging is namespaced per run (HSP-397): two concurrent runs never
# overwrite each other's staged inputs.
if [ -f "${SCRIPT_DIR}/test-cost-history.py" ]; then
    INPUTS_DIR="${HISTORY_DIR}/inputs/${RUN_ID}"
    if mkdir -p "${INPUTS_DIR}/logs" \
        && cp "${REPORT_PATH}" "${INPUTS_DIR}/report.json" \
        && find "${RUN_DIR}/logs" -maxdepth 1 -type f -name '*.log' -exec cp -t "${INPUTS_DIR}/logs/" {} + \
        && python3 "${SCRIPT_DIR}/test-cost-history.py" record \
            --source-type test-affected \
            --input "${INPUTS_DIR}/report.json" \
            --logs-dir "${INPUTS_DIR}/logs" \
            --out-dir "${HISTORY_DIR}" \
            --render; then
        :
    else
        echo "aviso: no se pudo registrar el historico de coste de pruebas (el veredicto no cambia)" >&2
    fi
fi

# Presupuesto agotado (HSP-392): el informe ya dice cuantos gates quedaron
# sin ejecutar; aqui se nombra la reevaluacion seleccionable. Un cancelado
# nunca cuenta como verde.
if budget_expired; then
    # La propuesta nombra solo lo pendiente del PRESUPUESTO: lo excluido por
    # --only-gates no es pendiente de nadie, fue excluido a proposito.
    PENDING_GATES="$(awk -F'\t' '$2 == "NOT_RUN" && $5 !~ /fuera de la seleccion/ { print $1 }' "${RESULTS}" | paste -sd ',' -)"
    echo "── presupuesto agotado ──"
    echo "  la ejecucion supero el presupuesto de ${BUDGET_SECONDS} s:"
    echo "  se pararon solo los grupos de proceso registrados por este script (fencing)."
    if [ -n "${PENDING_GATES}" ]; then
        echo "  gates no ejecutados (NOT_RUN; un cancelado nunca es un PASS): ${PENDING_GATES}"
        echo "  reevaluacion seleccionable:"
        echo "    scripts/test-affected.sh ${BASE_REF} --only-gates \"${PENDING_GATES}\""
    else
        echo "  no quedaban gates pendientes al agotarse el presupuesto."
    fi
fi

exit "${report_rc}"
