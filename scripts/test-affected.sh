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
#                 motivo (reevaluacion seleccionable: una corrida parcial
#                 nunca cuenta como verde entero)
#   --report RUTA   donde escribe el informe JSON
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

PLAN_DIR="${GIT_ROOT}/target/test-affected"
mkdir -p "${PLAN_DIR}/logs"

if [ -z "${REPORT_PATH}" ]; then
    REPORT_PATH="${PLAN_DIR}/report.json"
elif [ "${REPORT_PATH#/}" = "${REPORT_PATH}" ]; then
    REPORT_PATH="${GIT_ROOT}/${REPORT_PATH}"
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
        --out "${PLAN_DIR}/plan.json" \
        --tsv "${PLAN_DIR}/plan.tsv"; then
    echo "no se pudo calcular el plan de lo afectado: no se ejecuta ninguna prueba" >&2
    exit 1
fi

echo "── comparacion ──"
echo "  base: ${BASE_REF} -> ${BASE_COMMIT} (ancestro comun ${MERGE_BASE})"
echo "  commit: ${HEAD_COMMIT} (${BRANCH})"
echo "  ficheros cambiados: $(printf '%s\n' "${FILES}" | grep -c . || true)"

python3 "${PLANNER}" explain --plan "${PLAN_DIR}/plan.json"

# ─────────────────── la seleccion de reevaluacion ───────────────────

# --only-gates (HSP-392): reevaluacion seleccionable. Los gates fuera de la
# seleccion se declaran NOT_RUN con su motivo: una corrida parcial nunca
# cuenta como verde entero.
declare -A ONLY_GATES_SET=()
if [ -n "${ONLY_GATES}" ]; then
    PLAN_GATES="$(python3 - "${PLAN_DIR}/plan.json" <<'PYSEL'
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
        --plan "${PLAN_DIR}/plan.json" \
        --out "${REPORT_PATH}" \
        --mode plan \
        --limits "${LIMITS}"
    exit 0
fi

SCHEDULE_DIR="${PLAN_DIR}/schedule"
COMPILE_STATUS_DIR="${SCHEDULE_DIR}/compile_status"
RESULTS_DIR="${PLAN_DIR}/results.d"
PHASES_DIR="${PLAN_DIR}/phases.d"
OUTPUT_DIR="${PLAN_DIR}/output.d"

rm -rf "${SCHEDULE_DIR}" "${RESULTS_DIR}" "${PHASES_DIR}" "${OUTPUT_DIR}"
rm -f "${PLAN_DIR}"/logs/*.log "${PLAN_DIR}"/logs/*.usage
mkdir -p "${PLAN_DIR}/logs" "${SCHEDULE_DIR}" "${COMPILE_STATUS_DIR}" "${RESULTS_DIR}" "${PHASES_DIR}" "${OUTPUT_DIR}"

RESULTS="${PLAN_DIR}/results.tsv"
: > "${RESULTS}"

# Per-phase measurements (HSP-290): one row per measured step of a gate with
# gate, phase, status, duration_ms, cpu_user_ms, cpu_sys_ms, max_rss_kib.
# CPU and RSS come from GNU time (rusage of the reaped process tree); where
# the host has no GNU time they are written as UNKNOWN, never as zero.
PHASES="${PLAN_DIR}/phases.tsv"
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

# ───────────── presupuesto de entrega y cancelacion (HSP-392) ─────────────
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
# El estado es POR CORRIDA (namespacing con $$): dos corridas concurrentes
# del script no comparten registros ni flag, un vigilante huerfano no puede
# barrer el WORKERS_DIR de otra corrida, y un flag escrito por una corrida no
# rotula la de al lado. El pid puede reciclarse: por eso el borrado al empezar
# la ejecucion limpia SIEMPRE las rutas de esta corrida.
BUDGET_ACTIVE=0
WORKERS_DIR="${PLAN_DIR}/budget.$$.workers.d"
EXPIRED_FLAG="${PLAN_DIR}/budget.$$.expired"
WATCHDOG_PID=""

register_worker() {
    : > "${WORKERS_DIR}/$1"
}

unregister_worker() {
    rm -f "${WORKERS_DIR}/$1"
}

budget_expired() {
    [ -f "${EXPIRED_FLAG}" ]
}

# El vigilante del presupuesto: espera la fecha limite, declara el
# agotamiento y frena los grupos registrados. No mira ninguna otra cosa de
# la maquina: lo que no registro este script no es candidato.
budget_watchdog() {
    local deadline="$1" pgid
    while [ "$(now_ms)" -lt "${deadline}" ]; do
        sleep 1
    done
    : > "${EXPIRED_FLAG}"
    if [ -d "${WORKERS_DIR}" ]; then
        for pgid in "${WORKERS_DIR}"/*; do
            [ -e "${pgid}" ] || continue
            kill -TERM -- "-$(basename "${pgid}")" 2>/dev/null || true
        done
    fi
    sleep 5
    if [ -d "${WORKERS_DIR}" ]; then
        for pgid in "${WORKERS_DIR}"/*; do
            [ -e "${pgid}" ] || continue
            kill -KILL -- "-$(basename "${pgid}")" 2>/dev/null || true
        done
    fi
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

append_phase_file() {
    # file, gate, phase, status, duration, user, sys, rss
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$2" "$3" "$4" "$5" "$6" "$7" "$8" >> "$1"
}

# Materialize the structured execution schedule from plan.json (compile_plan + lanes).
# Uses ASCII unit separator (0x1f) because it is non-whitespace for bash IFS, so
# empty fields never collapse and spaces inside commands/reasons are preserved.
if ! python3 - "${PLAN_DIR}/plan.json" "${SCHEDULE_DIR}" <<'PYEOF'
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
    echo "no se pudo leer el schedule de ${PLAN_DIR}/plan.json" >&2
    exit 1
fi

# Runs one measured step and sets STEP_EXIT, STEP_MS, STEP_USER, STEP_SYS,
# STEP_RSS. The step runs under `bounded` when limits apply, with the GNU time
# wrapper INSIDE the bound so the rusage covers the real process tree.
run_step() {
    local command="$1" log="$2"
    local usage="${log}.${BASHPID:-$$}.usage" start end step_pid step_pgid
    local -a wrapper=()
    : > "${usage}"
    if [ "${HAVE_TIME}" = "1" ]; then
        wrapper=(/usr/bin/time -o "${usage}" -f '%U %S %M')
    fi

    start="$(now_ms)"
    if [ "${BUDGET_ACTIVE}" = "1" ]; then
        # Paso cercado (HSP-392): se registra el GRUPO REAL del paso, no su
        # pid. En el shell principal con `set -m` el paso es lider de su
        # grupo (pgid == pid), pero dentro del subshell worker de la lane
        # paralela NO lo es (bash 5.3: hereda el grupo del worker), y un
        # kill -- -pid ajeno a un grupo falla con ESRCH. El pgid leido de ps
        # es correcto en ambos carriles; si el paso ya termino, no hay nada
        # que registrar.
        if [ "${USE_BOUNDED}" = "1" ]; then
            bounded "${wrapper[@]}" bash -c "${command}" > "${log}" 2>&1 &
        else
            "${wrapper[@]}" bash -c "${command}" > "${log}" 2>&1 &
        fi
        step_pid=$!
        step_pgid="$(ps -o pgid= -p "${step_pid}" 2>/dev/null || true)"
        step_pgid="$(printf '%s' "${step_pgid}" | tr -d '[:space:]')"
        if [ -n "${step_pgid}" ]; then
            register_worker "${step_pgid}"
        fi
        if wait "${step_pid}" 2>/dev/null; then STEP_EXIT=0; else STEP_EXIT=$?; fi
        if [ -n "${step_pgid}" ]; then
            unregister_worker "${step_pgid}"
        fi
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

# Detect skip-only cargo test output (exit 0 with 0 passed, 0 failed, and
# >0 ignored or explicit NOT_RUN/SKIP marker) so skipped tests never report PASS.
detect_skip_only_log() {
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
        /^[[:space:]]*(NOT_RUN:|SKIPPED(:|[[:space:]]|$)|SKIP:)/ {
            skips += 1
            if (skip_line == "") {
                skip_line = $0
            }
        }
        END {
            if (passed == 0 && failed == 0 && (ignored > 0 || skips > 0)) {
                if (skip_line != "") {
                    print skip_line
                } else {
                    printf "NOT_RUN: 0 passed; 0 failed; %d ignored\n", ignored
                }
                exit 0
            }
            exit 1
        }
    ' "${log}" 2>/dev/null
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
    local cp_idx group command safe_group compile_key compile_log result_file phase_file status_file status note
    for row in "${cp_rows[@]}"; do
        IFS=$'\x1f' read -r cp_idx group command <<< "${row}"
        safe_group="$(sanitize_key "${group}")"
        compile_key="compile_plan:${group}"
        compile_log="${PLAN_DIR}/logs/compile_plan_${safe_group}.log"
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
    local log="${PLAN_DIR}/logs/${safe_gate}.log"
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

    echo "── ${gate} [${lane}] ──"
    echo "  porque ${reason}"
    echo "  ${command}"

    duration=0
    exit_code=0
    status=""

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

            run_step "${exec_command}" "${log}"
            exit_code="${STEP_EXIT}"
            duration="${STEP_MS}"

            if [ "${exit_code}" -eq 0 ]; then
                if skip_reason="$(detect_skip_only_log "${log}")"; then
                    status="NOT_RUN"
                    note="${skip_reason}; log: ${log}"
                    append_phase_file "${phase_file}" "${gate}" execution NOT_RUN \
                        "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
                else
                    status="PASS"
                    note="log: ${log}"
                    append_phase_file "${phase_file}" "${gate}" execution PASS \
                        "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
                fi
            elif [ "${exit_code}" -eq 77 ]; then
                status="NOT_RUN"
                note="$(grep -m1 '^NOT_RUN:' "${log}" || echo "NOT_RUN: el gate salio con 77")"
                note="${note}; log: ${log}"
                append_phase_file "${phase_file}" "${gate}" execution NOT_RUN \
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
                run_step "${command}" "${log}"
                duration=$(( duration + STEP_MS ))
                exit_code="${STEP_EXIT}"
                if [ "${exit_code}" -eq 0 ]; then
                    if skip_reason="$(detect_skip_only_log "${log}")"; then
                        status="NOT_RUN"
                        note="${skip_reason}; log: ${log}"
                        append_phase_file "${phase_file}" "${gate}" execution NOT_RUN \
                            "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
                    else
                        status="PASS"
                        note="log: ${log}"
                        append_phase_file "${phase_file}" "${gate}" execution PASS \
                            "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
                    fi
                elif [ "${exit_code}" -eq 77 ]; then
                    status="NOT_RUN"
                    note="$(grep -m1 '^NOT_RUN:' "${log}" || echo "NOT_RUN: el gate salio con 77")"
                    note="${note}; log: ${log}"
                    append_phase_file "${phase_file}" "${gate}" execution NOT_RUN \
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
        run_step "${command}" "${log}"
        exit_code="${STEP_EXIT}"
        duration="${STEP_MS}"
        if [ "${exit_code}" -eq 0 ]; then
            status="PASS"
            note="log: ${log}"
            append_phase_file "${phase_file}" "${gate}" "${phase}" PASS "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
        elif [ "${exit_code}" -eq 77 ]; then
            # Un gate que sale con 77 declara que no pudo verificar nada:
            # NOT_RUN, nunca PASS (HSP-273).
            status="NOT_RUN"
            note="$(grep -m1 '^NOT_RUN:' "${log}" || echo "NOT_RUN: el gate salio con 77")"
            note="${note}; log: ${log}"
            append_phase_file "${phase_file}" "${gate}" "${phase}" NOT_RUN "${STEP_MS}" "${STEP_USER}" "${STEP_SYS}" "${STEP_RSS}"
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
        if [ "${exit_code}" -eq 0 ]; then
            status="PASS"
            note="log: ${log}"
        elif [ "${exit_code}" -eq 77 ]; then
            status="NOT_RUN"
            note="$(grep -m1 '^NOT_RUN:' "${log}" || echo "NOT_RUN: el gate salio con 77")"
            note="${note}; log: ${log}"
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
    if [ "${status}" = "NOT_RUN" ]; then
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
            write_result_file "${res_file}" "${gate}" "NOT_RUN" 0 0 \
                "fuera de la seleccion --only-gates (reevaluacion seleccionable)"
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
        # no es lider, asi que el registro que importa es este. Solo con
        # presupuesto: sin el no hay vigilante ni registro que mantener.
        if [ "${BUDGET_ACTIVE}" = "1" ]; then
            register_worker "${pid}"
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
            unregister_worker "${all_pids[$i]}"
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
            write_result_file "${RESULTS_DIR}/${idx}_${safe_gate}.tsv" "${gate}" "NOT_RUN" 0 0 \
                "fuera de la seleccion --only-gates (reevaluacion seleccionable)"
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
# El estado de una corrida anterior no puede envenenar esta: sin este
# borrado, un budget.expired viejo cancelaria una corrida sin presupuesto.
rm -f "${EXPIRED_FLAG}"
rm -rf "${WORKERS_DIR}"
if [ "${BUDGET_SECONDS}" -gt 0 ]; then
    BUDGET_ACTIVE=1
    set -m
    mkdir -p "${WORKERS_DIR}"
    budget_watchdog "$(( RUN_START_MS + BUDGET_SECONDS * 1000 ))" &
    WATCHDOG_PID=$!
    # El vigilante muere con su script: en salida normal (ya lo matamos
    # abajo), por senal (TERM/INT convierten en exit para que corra el trap
    # de EXIT), y su estado es de esta corrida y de nadie mas.
    trap 'trap - TERM INT; kill "${WATCHDOG_PID}" 2>/dev/null || true; rm -rf "${WORKERS_DIR}"; rm -f "${EXPIRED_FLAG}"' EXIT
    trap 'exit 143' TERM
    trap 'exit 130' INT
    echo "  presupuesto: ${BUDGET_SECONDS} s de pared; al agotarse se paran solo los grupos propios (fencing)"
fi
run_compile_plan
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

report_rc=0
python3 "${PLANNER}" report \
    --plan "${PLAN_DIR}/plan.json" \
    --results "${RESULTS}" \
    --phases "${PHASES}" \
    --wall-duration-ms "${WALL_DURATION_MS}" \
    --out "${REPORT_PATH}" \
    --mode run \
    --limits "${LIMITS}" || report_rc=$?

# Register the run in the local cost history. The history is evidence, not a
# gate: a failed registration never changes the verdict, but it is NEVER
# silent -- the warning goes to stderr (HSP-290). The recorder only reads
# inputs under target/reports, so the report and the logs are staged there.
if [ -f "${SCRIPT_DIR}/test-cost-history.py" ]; then
    HISTORY_DIR="${GIT_ROOT}/target/reports"
    INPUTS_DIR="${HISTORY_DIR}/inputs"
    if mkdir -p "${INPUTS_DIR}/logs" \
        && cp "${REPORT_PATH}" "${INPUTS_DIR}/report.json" \
        && { find "${INPUTS_DIR}/logs" -type f -name '*.log' -delete; find "${PLAN_DIR}/logs" -maxdepth 1 -type f -name '*.log' -exec cp -t "${INPUTS_DIR}/logs/" {} +; } \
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
