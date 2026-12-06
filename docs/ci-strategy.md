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

> Lectura del piloto REV-07 sobre el árbol `e169ccd` (medición) y `3e0521a`+`b009596`
> (mecanismo demostrado). La evidencia completa está en
> [`evidence/hsp392-rev07-medicion-e169ccd.txt`](../evidence/hsp392-rev07-medicion-e169ccd.txt)
> y [`evidence/hsp392-rev07-presupuesto-3e0521a.txt`](../evidence/hsp392-rev07-presupuesto-3e0521a.txt).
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
  el vigilante para **solo** los grupos de proceso que el script registró (fencing por
  grupos con `set -m`; demostrado con un proceso ajeno `setsid` que sobrevive), lo no
  corrido queda **NOT_RUN con motivo** (nunca PASS ni FAIL), candidato y evidencia
  (plan, results, phases, logs, informe) quedan guardados, y la re-evaluación es
  **seleccionable** con `--only-gates`. Sin falso verde: una corrida parcial o cancelada
  sale distinta de 0.
- La cancelación usa grupos de proceso, no pidfd: el pid de un grupo muerto puede en
  teoría reciclarse antes del KILL de gracia (5 s). Ventana estrecha, mejora propuesta.

Límites declarados de la medición: «frío» es frío de target-dir, no absoluto (sccache es
el `rustc-wrapper` declarado y comparte cache entre worktrees); p95 frío con n≥2, el
freno absoluto sin cache y los ITs de Dgraph del gate raíz quedan NOT_RUN (la receta del
carril propio `hsp392-*` existe y no se levantó: se midió el flujo del día a día, que
corre sin Dgraph). El gate raíz falla en esta máquina por una causa externa declarada
(falta `ansible-galaxy`); por el fail-fast de cargo, los binarios del gate raíz
posteriores a `hsp217_galaxy_client` no corrieron en ninguna vuelta.
