# Estrategia de CI de Artifacts

> Reescrito el 2026-11-26 (HSP-317). La versión anterior describía GitHub Actions
> (`workflow_dispatch`, un job `nextest-serial`); en este repositorio no existe `.github` y
> no hay CI remota.

## Decisión vigente

- La CI es **local** y la lleva PipelineK: la definición única es [`pipeline.kts`](../pipeline.kts).
  La prohibición de CI remota es una decisión vigente, no una preferencia.
- Las etapas (`validate`, `contract`, `fast`, `integration`, `infrastructure`, `e2e`, entre otras)
  y su razón de ser están descritas en la cabecera de `pipeline.kts`. Cada suite se ejecuta
  exactamente una vez, y `tests/ci_suites.rs` lo comprueba contra los tests que existen en disco.
- El único perfil de producción es Dgraph (el motor embebido se retiró en HSP-314). Las pruebas
  de integración con base de datos corren contra Dgraph.
- La suite con `cargo nextest ... --test-threads=1` queda fuera de `pipeline.kts` a propósito
  (se ejecuta aparte): duplicaría la cobertura en cada ejecución sin estar en el camino de la entrega.

## Medición histórica (2026-11-10)

> **HISTÓRICO (HSP-314, 2026-11-26).** Medida sobre el motor embebido retirado; no es
> reproducible en `main`. Se conserva solo como registro de por qué `nextest` salió del
> camino crítico.

En el workspace local, con la caché caliente:

| Comando | Tiempo | Resultado |
| --- | ---: | --- |
| `cargo test --workspace --no-fail-fast` | 43.35 s | verde |
| `cargo nextest run --workspace --no-fail-fast` | 100.36 s | 891/893; 2 fallos por contención de RocksDB/binary bajo paralelismo |

## Límites

- La medición histórica es local y de una sola ejecución; no se ha repetido sobre Dgraph.
- Los tests de binario/distribución siguen siendo costosos.

## Piloto de presupuesto de entrega (HSP-392, 2026-12-06)

> Lectura del piloto REV-07 sobre el árbol `e169ccd` (medición), `3e0521a`+`b009596`
> (mecanismo) y la ronda de corrección F1-F3 con la demo de cancelación en la lane
> paralela (`evidence/hsp392-rev07-fencing-paralelo-38d8fe8.txt`). La evidencia completa
> está en
> [`evidence/hsp392-rev07-medicion-e169ccd.txt`](../evidence/hsp392-rev07-medicion-e169ccd.txt),
> [`evidence/hsp392-rev07-presupuesto-3e0521a.txt`](../evidence/hsp392-rev07-presupuesto-3e0521a.txt)
> y [`evidence/hsp392-rev07-fencing-paralelo-38d8fe8.txt`](../evidence/hsp392-rev07-fencing-paralelo-38d8fe8.txt).
> Piloto de medición: lo que sigue es lo medido, no lo prometido.

El flujo selectivo del día a día (`scripts/test-affected.sh`) se midió sobre UN cambio
representativo real de esta ola (la forma de HSP-390: catálogo + test + docs), que genera
6 gates (4 de test con el API raíz arrastrado por dependencia, fmt y clippy de catálogo),
un solo `compile_plan` y dos lanes. Cuatro vueltas con recursos equivalentes (misma
máquina sin otros builds, target-dir aislado, mismo wrapper `bounded`+GNU time):

| Vuelta | Estado del target | Wall | Compilación | Enlazado | Ejecución |
| --- | --- | ---: | ---: | ---: | ---: |
| R1 forma legacy (compila por gate) | limpio | 537,8 s | 215,0 s | 293,5 s | 28,9 s |
| R2 flujo actual (compile-once) | limpio | 551,3 s | 419,1 s (compile_plan) + 91,3 s (clippy) | incluido | 147,3 s |
| R3 re-corrida del mismo cambio | tibio | 38,8 s | 12,3 s | incluido | 28,3 s |
| R4 re-corrida del mismo cambio | tibio | 28,1 s | 1,8 s | incluido | 28,1 s |

Lecturas con acreditación:

- **Re-corrida del mismo cambio: 551,3 s → 38,8 s (−512,5 s, −92,9 %).** Lo que se salta
  con procedencia comprobable (fingerprints de cargo sobre árbol y SHA idénticos) es la
  compilación y el enlazado; lo que **se re-ejecuta siempre** son las garantías de test
  (~28 s en estado estable): el mecanismo no tiene recibos de ejecución reutilizables.
  Ese hueco queda medido, no cerrado.
- **Compile-once ahorra trabajo de compilación (−72,5 s, −14,7 %), pero el wall de esta
  muestra casi no se mueve**: la forma secuencial legacy calentaba por accidente el
  espacio check→clippy (clippy de catálogo: 16,9 s caliente frente a 91,3 s frío en su
  lane). La mejora propuesta —no implementada— está en el informe de la tarea.
- **Presupuesto agotado**: `--budget-seconds` acota el wall de la ejecución; al agotarse,
  el vigilante para **solo** los grupos de proceso que el script registró para sus pasos,
  lo no corrido queda **NOT_RUN con motivo** (nunca PASS ni FAIL), candidato y evidencia
  (plan, results, phases, logs, informe) quedan guardados, y la re-evaluación es
  **seleccionable** con `--only-gates` (que no aparece en la propuesta: lo excluido por
  selección no está pendiente de nadie). Sin falso verde: una corrida parcial o cancelada
  sale distinta de 0.
- **Qué queda cercado y por qué (tras el fix F1 de la corrección):** en el shell
  principal con `set -m`, el **worker** de la lane `parallel_isolated` es el líder de su
  grupo de procesos — el paso lanzado dentro de él **no** lo es (hereda el grupo del
  worker; en bash 5.3 `$-` sigue mostrando `m` dentro del subshell, así que no sirve para
  discriminar). Por eso el fence registra el **grupo del worker** en esa lane y el **pgid
  real** del paso (leído de `ps`) para `compile_plan` y el carril exclusivo. Si el
  presupuesto mata a un worker, la recolección lo rotula NOT_RUN con motivo, no FAIL.
  El estado del presupuesto es **por corrida** (`budget.$$.workers.d` y
  `budget.$$.expired` namespaced con `$$`: dos corridas concurrentes no se pisan y un
  vigilante huérfano no barre el registro de otra; F2) y el vigilante muere con su script
  (trap de EXIT; TERM/INT convierten en exit). Demostrado con un proceso ajeno `setsid`
  que sobrevive y con un sleeper paralelo de 45 s cancelado por un presupuesto de 2 s en
  el test focal y por un presupuesto corto sobre el plan real.
- **Escapes declarados del fence**: (1) los contenedores docker/podman de los gates
  compose y helm son hijos del daemon y viven **fuera** del grupo cercado; el TERM del
  presupuesto no les ejecuta su `trap cleanup EXIT` y el KILL de gracia (5 s) no los
  alcanza — tras cancelar un gate compose/helm pueden quedar contenedores y toca
  `podman/docker down` manual; (2) si un wrapper de recursos moviera el comando a otra
  sesión o grupo (un `setsid` interno, una unit transient que no sea `--scope`), ese
  subárbol escaparía al fence — hoy ni `bld` (sin slice: `exec` tal cual) ni
  `systemd-run --scope` crean grupo nuevo, pero es una dependencia del entorno que hay
  que vigilar; (3) el pid de un grupo muerto puede en teoría reciclarse antes del KILL
  de gracia (5 s): ventana estrecha, mejora propuesta (pidfd).

Límites declarados de la medición: «frío» es frío de target-dir, no absoluto (sccache es
el `rustc-wrapper` declarado y comparte cache entre worktrees); p95 frío con n≥2, el
freno absoluto sin cache y los ITs de Dgraph del gate raíz quedan NOT_RUN (la receta del
carril propio `hsp392-*` existe y no se levantó: se midió el flujo del día a día, que
corre sin Dgraph). El gate raíz falla en esta máquina por una causa externa declarada
(falta `ansible-galaxy`); por el fail-fast de cargo, los binarios del gate raíz
posteriores a `hsp217_galaxy_client` no corrieron en ninguna vuelta.
