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
  de gracia (5 s): ventana estrecha, cerrada en HSP-397 (ver abajo).

Límites declarados de la medición: «frío» es frío de target-dir, no absoluto (sccache es
el `rustc-wrapper` declarado y comparte cache entre worktrees); p95 frío con n≥2, el
freno absoluto sin cache y los ITs de Dgraph del gate raíz quedan NOT_RUN (la receta del
carril propio `hsp392-*` existe y no se levantó: se midió el flujo del día a día, que
corre sin Dgraph). El gate raíz falla en esta máquina por una causa externa declarada
(falta `ansible-galaxy`); por el fail-fast de cargo, los binarios del gate raíz
posteriores a `hsp217_galaxy_client` no corrieron en ninguna vuelta.

### Aislamiento de corridas y cancelación verificada (HSP-397, 2026-12-06)

> Corrección de la reauditoría externa (gaps F12+F13) sobre el mecanismo de 392. Los huecos
> se demostraron primero como ROJO deterministas (dos corridas concurrentes que se pisan;
> un presupuesto que expira tras terminar un paso de la lane paralela y no alcanza al
> worker vivo) y después se cerraron. La revisión del mecanismo vive en
> `scripts/test-affected.sh`; los ROJO y su cierre, en `scripts/test_test_affected.py`.

- **Cada corrida vive en su propio directorio** `target/test-affected/run.<pid>/` — plan,
  schedule, results, phases, output, logs, informe y registro de cancelación. Dos corridas
  concurrentes en el mismo checkout ya no comparten —ni se borran mutuamente— el estado
  (el arranque de una ya no hace `rm -rf` de lo que la otra está escribiendo). Los restos
  de corridas muertas se barren al arranque comprobando la existencia del pid dueño en
  `/proc` (un pid vivo de otra corrida nunca se toca) y la ruta de la propia corrida se
  limpia siempre al empezar, porque el pid puede reciclarse. El informe por defecto vive
  dentro del directorio de la corrida; `--report` sigue teniendo la última palabra.
- **El registro de cancelación es por ROL** (`<pgid>.worker`, `<pgid>.step`): en la lane
  paralela el paso comparte el grupo del worker y antes se disputaban UN fichero; el
  unregister del paso solo borra su fichero y el registro del worker sobrevive, así que un
  presupuesto que expira después de terminar un paso sigue alcanzando al worker vivo.
- **Re-verificación de identidad antes de CADA señal**: cada fichero de registro guarda el
  token del líder del grupo (pid + `lstart` de `ps`, `LC_ALL=C`) y antes de señalar se
  compara contra la tabla de procesos viva; cualquier diferencia (líder muerto, pid
  reciclado en otro proceso, grupo distinto) significa «no es nuestro» y no se señala
  nada. Un pgid reciclado jamás recibe una señal de este script: el hueco (3) de 392 queda
  cerrado sin pidfd (decisión escrita en HSP-397: pidfd descartado para este script).
- **La ventana lanzamiento→registro queda acotada por ambos lados**: el pgid del paso se
  deduce del contexto de lanzamiento (líder propio en el shell principal con `set -m`; el
  grupo del worker dentro del subshell, que sí es líder) sin leer `ps` antes de quedar
  registrado; la lectura de `ps` posterior queda como comprobación cruzada que corrige el
  registro, nunca como fuente. Si el presupuesto ya expiró, el paso se cancela a sí mismo
  tras registrarse; y el vigilante re-pasa TERM durante toda la gracia, de modo que un
  registro posterior al agotamiento lo alcanza un pase posterior.
- **TERM/INT cancelan los descendientes propios registrados**: la señal convierte en exit
  y el trap de EXIT mata primero al vigilante y luego señala (con re-verificación y gracia
  breve) todos los grupos registrados de la corrida antes de limpiar su estado.
- **Límites declarados de esta corrección (demostrados sobre el script real)**: sin
  presupuesto no hay registro ni grupos propios. Y los gates de ese modo corren como
  comandos asíncronos de un bash sin job control, así que por semántica de bash
  **ignoran SIGINT por herencia** — ni un INT dirigido solo al pid del script ni el
  Ctrl-C del terminal les llega: el script muere y los gates siguen hasta su fin natural
  (demostrado: INT al pid y al grupo dejan la suite viva). Solo un TERM/KILL dirigido a
  sus pids o grupos los alcanza. Con presupuesto, en cambio, la cancelación del trap de
  EXIT usa TERM/KILL sobre los grupos registrados y sí los para. Un descendiente cuyo
  grupo quedó huérfano (el líder registrado murió antes de la cancelación) queda fuera
  del fence, igual que los contenedores docker/podman y los `setsid` internos ya
  declarados en 392: son los mismos escapes de siempre, no nuevos. El staging del
  historial de coste (`target/reports/inputs`) también es por corrida; los `runs/*.json`
  que el registrador escribe comparten directorio y un `run_id` colisionable en teoría
  entre dos corridas del mismo commit en el mismo segundo: el historial es evidencia, no
  gate, y el veredicto nunca depende de él.

### Garantías obligatorias y recibos de ejecución (HSP-398, 2026-12-06)

> Corrección de la reauditoría externa (gaps F14+F15). Los huecos se demostraron primero
> como ROJO deterministas con cargo real (`evidence/hsp398-rojo-f14-f15-3d00a6b.txt`) y
> después se cerraron; el VERDE con la medición vive en
> `evidence/hsp398-verde-recibos-401870d.txt`.

- **El plan declara garantías obligatorias.** Todo gate que el plan selecciona porque
  algo relevante cambió lleva `mandatory: true`: una garantía obligatoria **sin resultado
  ejecutado** — nunca corrió, «solo omitidas», cancelada, u omisiones que el plan no
  declaró — fuerza NOT_RUN del informe y salida 1. El detector dejó de mirar solo el
  caso `passed == 0`: cuenta garantías ejecutadas y omisiones por nombre, así que
  «1 passed + 1 omitida» y «0 ejecutadas sin omisión explícita» ya no acreditan PASS.
- **Los skips legítimos son solo los opcionales declarados.** La declaración no la
  inventa el corredor: la produce el toolchain de la propia garantía. Son válidas dos
  rutas: el `#[ignore]` que el binario lista en `--ignored --list` (el `--list` estable
  marca TODOS los tests `: test`, incluso los ignorados — por eso el listado de
  ignorados es la declaración), y la valla doctest ```ignore reconocida por
  (fichero, línea), que es exactamente como el log nombra al doctest. Toda otra omisión
  — marcadores `NOT_RUN:`/`SKIP:` con salida 0, omisiones contadas que el parser no
  puede nombrar, corridas vacías — queda NOT_RUN (fallo cerrado). Un gate que el plan
  declare opcional (`mandatory: false`) puede quedarse en skip legítimo sin bloquear el
  informe, y el informe lo marca `skip_legitimate`.
- **Recibos de ejecución reutilizables (F15).** Un gate que ejecuta y pasa deja recibo
  en `target/test-affected/receipts/` con copia del log y su SHA. La identidad del
  recibo (`receipt_id`) es **solo sus entradas relevantes**: las fuentes que cubre (por
  paquete: directorios de código, manifiesto y `build.rs`; `Cargo.lock` y toolchain para
  gates cargo; el cierre de dependencias del workspace para clippy, conservador), el
  comando, y el **SHA del artefacto compilado** — el paso de compilación corre con
  `--message-format=json`, cuyos mensajes `compiler-artifact` (también para unidades
  fresh) dan los ejecutables que el manifiesto hashea por corrida; y el **overlay de
  causas de selección** del plan: las entradas de las causas policy, config, openapi,
  frontend, chart, deploy, scripts, pipeline, toolchain, lockfile y unclassified
  entran en el hash de todos los recibos de la corrida (una política o configuración
  que la garantía lee en runtime nunca mueve los bytes del artefacto: solo su
  contenido puede invalidar). La identidad del
  corredor (agente, sesión, tarea, run, host) queda grabada como procedencia y **nunca**
  invalida nada. Una re-corrida con las mismas entradas acredita por recibo — status
  `RECEIPT` en results/phases, y PASS con `accreditation: "receipt"` en el informe,
  trazable al recibo — sin re-ejecutar; un cambio de entrada relevante invalida solo lo
  que cambió; un FAIL con idéntico `receipt_id` **borra** el recibo (entradas idénticas
  con resultado distinto = garantía no estable, y un PASS viejo no puede lavarlo).
- **Composición parcial + re-evaluación.** En una re-evaluación `--only-gates`, lo que
  queda fuera de la selección se acredita con su recibo cuando **esta corrida** puede
  probar su frescura (un gate cargo exige que su grupo de compilación haya pasado en
  esta corrida; un gate sin grupo se liga a ficheros y no necesita build). Sin recibo
  válido sigue NOT_RUN: una corrida parcial sin composición nunca es verde entera.
- **Medición (frío y caliente por separado, forma de 2 crates hoja, 6 gates + 1
  compile_plan):** frío (target-dir fresco, sin recibos) 181,05 s; caliente sin recibos
  35,18 s; caliente con recibos **2,02 s** (huella de compilación + verificación de
  entradas); caliente con UNA entrada invalidada 5,89 s (solo los 3 gates del paquete
  editado re-pagan). El ahorro estructural pendiente de 392 (no re-ejecutar garantías
  ya acreditadas) es el caliente contra caliente: −33,16 s (−94,3 %) en esta forma. En
  frío no hay ahorro y el mecanismo no lo finge.
- **Límites declarados de esta corrección**: la vía legacy (gate `cargo test` sin
  cobertura de `compile_plan`) no deja recibo ni declara omisiones de binario — fallo
  cerrado; los recibos son evidencia local sin firma (el precedente firmado es el
  manifiesto de release de FIX-04) y viven por worktree en `target/` (no cruzan
  worktrees ni sobreviven a un `cargo clean`: sin artefacto no hay frescura demostrable);
  `check-omissions` ejecuta los binarios con `--list`/`--ignored --list` solo cuando el
  log trae omisiones que declarar; dos `cargo clippy` sobre el mismo target-dir se
  serializan de facto por el lock de cargo. Recibos firmados y granularidad por test
  target quedan como propuesta, no como afirmación.
