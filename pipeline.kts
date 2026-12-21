// La CI de este repositorio es local, y la lleva PipelineK.
//
// Antes la llevaba GitHub Actions, y eso significaba dos cosas malas: los
// gates no se podían ejecutar sin enviar el código a otro sitio, y el
// repositorio tenía dos definiciones de la misma política —una aquí y otra
// en un YAML de otro repositorio—. Ahora hay una sola, y está aquí.
//
// La segmentación de las suites no es una decoración: cada suite se
// ejecuta **exactamente una vez**, y `tests/ci_suites.rs` la comprueba
// contra los tests que existen en disco, en los dos sentidos. Si una suite
// nombra un target que no existe, el gate falla; si un target no lo nombra
// ninguna suite, el gate falla. Un target que se queda fuera de todas las
// suites deja de ejecutarse sin que nadie se entere, y por eso el
// guardián existe.
//
// Las etapas van por responsabilidad observable:
//
//   validate       ¿el código está formatted, sin avisos y compila?
//   fast           los contratos y las pruebas unitarias, sin base ni procesos
//   doctests       los ejemplos del código, que no son un target y nadie los ve
//   integration    las pruebas que usan la base de datos embebida
//   infrastructure las que arrancan el servicio, lo reinician o lo ejecutan
//                  como proceso, y la conformidad de caja negra
//   e2e            la compatibilidad con clientes de verdad y con la suite
//                  oficial del `distribution-spec`
//   frontend       los componentes, que necesitan otro lenguaje y otro toolchain
//
// La conformidad de caja negra escribe su informe en
// `target/uat/raw-conformity.md`. Ese informe es la evidencia: una
// conformidad que solo existe en el log de una máquina se pierde en
// cuanto la máquina se limpia, y una suite que pasa sin escribir el
// informe no ha hecho su trabajo. Por eso el informe se archiva, y su
// ausencia hace fallar la etapa.
//
// El push de OCI Distribution tiene **su** informe, en
// `target/uat/oci-push-conformity.md`, y también se archiva. Son dos
// superficies y dos informes: un informe que certifica casos de OCI con
// el título de la conformidad cruda dice una cosa y su título otra.
//
// Y el índice, las etiquetas y los referrers tienen el suyo, en
// `target/uat/oci-index-conformity.md`. Son tres superficies y tres
// informes, y cada uno dice lo que **no** certifica: el del índice dice
// que el registro no valida firmas criptográficas, y el del push no
// puede decir lo mismo porque no las ha visto.
//
// La compatibilidad con clientes de verdad es una etapa aparte, porque
// necesita herramientas que el resto no necesita: la suite oficial del
// `distribution-spec` (que se compila con Go), el `podman`, el `docker`
// de la CLI y el `oras`. Su informe está en
// `target/uat/oci-compatibility.md`, y el detalle por prueba de la suite
// oficial, en `target/uat/oci-conformance/`. El contrato que dice qué se
// ha medido y con qué versiones está en `uat/UAT-OCI.md`.
//
// La suite con `nextest` queda fuera, a propósito: la ejecuta
// `cargo nextest run --workspace --no-fail-fast --test-threads=1`, que es
// el aislamiento por prueba, y las pruebas de binario
// necesitan un solo hilo. Duplicaría la cobertura en cada ejecución sin
// estar en el camino de la entrega.
//
// Las suites de shell de la release también se ejecutan aquí, y su fallo
// detiene la pipeline: `scripts/test-install.sh` construye un bundle firmado
// con una clave efimera, sin red y sin contenedores, y comprueba que el
// instalador acepta el bundle y rechaza los manipulados. Va en la etapa
// rápida porque no comparte estado, ni puertos, ni artefactos.
//
// La suite de la cadena de publicación (`scripts/test-publish-release.sh`)
// va en la etapa de infraestructura: hace pull de `registry:2` y levanta
// un contenedor en loopback, así que comparte el lock exclusivo de Podman
// de esa etapa y no cabe en la etapa rápida, que no admite contenedores
// ni puertos. Nunca contacta GHCR: ese push necesita credenciales del
// operador y sigue siendo manual.
//
// La suite de la distribución de la consola
// (`scripts/test-console-distribution.sh`) NO se ejecuta en la pipeline, y
// el motivo queda escrito: necesita `podman`, un alpha con ACL y el build del
// frontend con `npm`. Su coste —la instalación de las dependencias, la
// construcción de la consola y el Zero+Alpha con su ACL— no cabe en la etapa
// rápida, y meterla exigiría una etapa propia de conformance de la
// distribución, con un `NOT_RUN` explícito cuando el alpha no esté. El
// guardian de suites (`tests/ci_suites.rs`) comprueba que esta suite existe,
// que el motivo no está vacío y que la pipeline no la ejecuta por descuido.

// Execution mode:
//   full      default mode for transversal changes, releases, and full CI certification
//   selective local blast-radius mode delegating to scripts/test-affected.sh (fail-closed)
val pipelineMode =
    when ((System.getenv("HODEI_PIPELINE_MODE") ?: "full").trim().lowercase()) {
        "selective" -> "selective"
        else -> "full"
    }
val pipelineBase = (System.getenv("HODEI_PIPELINE_BASE") ?: "main").trim().ifEmpty { "main" }

// Cost-history comparability factors (HSP-591): full-mode stages run
// without the `bounded` cap, so their limits class is `none`; selective
// mode delegates caps to test-affected.sh and stays UNKNOWN here.
// Parallelism, cache temperature, and configuration are operator
// declarations passed through the environment, never invented.
val costLimitsClass = if (pipelineMode == "full") "none" else "UNKNOWN"
val costComparabilityFlags =
    "--limits $costLimitsClass " +
        "--effective-jobs \${HODEI_EFFECTIVE_JOBS:-UNKNOWN} " +
        "--cache-temperature \${HODEI_CACHE_TEMPERATURE:-unknown} " +
        "--configuration \${HODEI_CONFIGURATION:-UNKNOWN}"

// Each pipeline run owns its history directory; run IDs are safe path components.
fun generatedUatRunId(): String = java.util.UUID.randomUUID().toString()
val uatRunId = (System.getenv("HODEI_UAT_RUN_ID") ?: generatedUatRunId()).trim()
require(Regex("[A-Za-z0-9][A-Za-z0-9._-]{0,127}").matches(uatRunId)) { "invalid HODEI_UAT_RUN_ID" }
val pipelineReportsDir = "target/pipeline-runs/$uatRunId/target/reports"
val pipelineCargoDir = "target/pipeline-runs/$uatRunId/cargo-target"
val uatRunRoot = "target/uat/runs/$uatRunId"

fun measureCmd(
    stage: String,
    phase: String,
    command: String,
    skipStatusFile: String? = null,
    reportsDir: String = pipelineReportsDir,
    scriptPath: String = "scripts/test-cost-history.py",
): String {
    val skipFlag = if (skipStatusFile != null) " --skip-status-file '$skipStatusFile'" else ""
    // A gated test that prints SKIPPED and returns early must leave its
    // marker in the measured output: without --show-output cargo captures
    // the output of passing tests, the classifier sees a plain pass, and
    // the omission is invisible (HSP-495). Compile-only (--no-run)
    // commands execute no tests, so they get no libtest argument.
    val effectiveCommand =
        if (command.startsWith("cargo test") && !command.contains("--no-run") && !command.contains("--show-output")) {
            if (command.contains(" -- ")) "$command --show-output" else "$command -- --show-output"
        } else {
            command
        }
    return "env HODEI_UAT_RUN_ID='$uatRunId' HODEI_UAT_ROOT='$uatRunRoot' CARGO_TARGET_DIR='$pipelineCargoDir' python3 $scriptPath measure --out-dir $reportsDir --stage '$stage' --phase $phase$skipFlag -- $effectiveCommand"
}

// La variante que necesita el entorno: el comando se ejecuta con `bash -c`, y
// el shell es lo que puede exportar las variables que el target lee. Un
// comando sin shell no puede exportar nada, y un target que depende del
// entorno (el cliente real, el toolchain del laboratorio) se saltaria a si
// mismo sin que nadie lo note.
fun measureShellCmd(
    stage: String,
    phase: String,
    command: String,
    skipStatusFile: String? = null,
    reportsDir: String = pipelineReportsDir,
    scriptPath: String = "scripts/test-cost-history.py",
): String {
    val skipFlag = if (skipStatusFile != null) " --skip-status-file '$skipStatusFile'" else ""
    return "env HODEI_UAT_RUN_ID='$uatRunId' HODEI_UAT_ROOT='$uatRunRoot' CARGO_TARGET_DIR='$pipelineCargoDir' python3 $scriptPath measure --out-dir $reportsDir --stage '$stage' --phase $phase$skipFlag --shell '$command'"
}

// El toolchain del laboratorio del perfil packslip: el cliente `mise` y la
// herramienta de referencia `packslip` viven fuera del repositorio, y la
// etapa dice donde estan para que el target no se salte a si mismo. La ruta
// se puede cambiar con el entorno, y el valor por defecto es el del
// laboratorio de esta maquina.
val packslipToolchain =
    (System.getenv("HODEI_PACKSLIP_TOOLCHAIN") ?: "/var/mnt/DiscoAgentic/tools/packslip-toolchain").trim()

// La identidad de la corrida.
//
// Cada corrida tiene su propia raiz para la evidencia de la UAT, por
// debajo de `target/uat`: los productores de la corrida escriben ahi y
// los consumidores de la misma corrida leen de ahi. Dos corridas
// consecutivas no se pisan, y la evidencia de la corrida anterior sigue
// en disco cuando la siguiente empieza.
//
// La identidad se puede fijar con `HODEI_UAT_RUN_ID`, y si no se fija la
// genera la propia corrida: una raiz compartida por dos corridas es una
// raiz donde la evidencia de una se puede leer como la de otra.
// La raiz de la evidencia de esta corrida. Los pasos la reciben por el
// entorno (`HODEI_UAT_ROOT`), y los shell la expanden: el comando es el
// mismo que ejecuta el pipeline, no una copia del que ejecuta el test.
// Steps that do not use the measurement wrapper still receive the run root.
val uatEnv = listOf("HODEI_UAT_RUN_ID=$uatRunId", "HODEI_UAT_ROOT=$uatRunRoot")

pipeline {
    stages {
        // The history needs a real start: this stamp is where the duration
        // of the whole run is read from. The installed PipelineK has no
        // `post {}` finalizer on failure, so a measured command that stops
        // the pipeline archives phases and final verdict in this run root
        // itself (see `_finalize_failed_run`); a stamp still here at the
        // start of the next run means a failure outside any measured
        // command, and it is recorded as FAILED.
        stage("start (test cost history)") {
            withEnv(uatEnv) {
                timestamps {
                    // Exclusively reserve the run identity before writing any evidence.
                    sh("mkdir -p target/uat/runs && mkdir \"\$HODEI_UAT_ROOT\"")
                    sh("mkdir -p target/uat-archive && mkdir \"target/uat-archive/\$HODEI_UAT_RUN_ID\"")
                    sh("mkdir -p $pipelineReportsDir/runs")
                    sh("python3 scripts/test-cost-history.py pipeline-start --out-dir $pipelineReportsDir --suite 'pipeline:$pipelineMode' $costComparabilityFlags")
                    // The root of the evidence of this run. It is empty when
                    // the run starts, so a report that is inside it is a
                    // report of this run and not of another one. The stamp
                    // is what tells a report of this run from a report that
                    // was already there.
                    sh("printf '%s\n' \"\$HODEI_UAT_RUN_ID\" > \"\$HODEI_UAT_ROOT/run-id\"")
                    sh("touch \"\$HODEI_UAT_ROOT/started-at\"")
                    // Shared historical slots are not ours to move or erase.
                }
            }
        }

        if (pipelineMode == "selective") {
            stage("selective (affected blast radius)") {
                withEnv(listOf("HODEI_TEST_COST_REPORTS_DIR=$pipelineReportsDir")) {
                timestamps {
                    // Local selective mode: computes blast radius via scripts/test-affected.py,
                    // escalates fail-closed on global or unclassified changes, deduplicates
                    // targets, and records compile/link/execution phases plus NOT_RUN skips.
                    sh(
                        measureCmd(
                            "selective (affected blast radius)",
                            "execution",
                            "bash scripts/test-affected.sh $pipelineBase",
                        )
                    )
                }
                }
            }
        } else {
            stage("validate (format, lint and build)") {
                timestamps {
                    // El inventario de suites va primero: deriva los targets
                    // de prueba del workspace (metadatos de Cargo) y exige
                    // que cada uno lo nombre exactamente una fase. Un target
                    // omitido, duplicado o inexistente falla aqui, antes de
                    // clippy y antes de compilar las pruebas; la guarda Rust
                    // de las suites queda como contraste en la fase rapida.
                    sh(
                        measureCmd(
                            "validate:suite-inventory",
                            "setup",
                            "python3 scripts/test-affected.py check-pipeline-suites --root .",
                        )
                    )
                    // Separate setup (fmt) and compile/build phases once for the workspace:
                    // compiling all workspace test binaries here with --no-run avoids
                    // repeated cargo graph/linking work across downstream test stages.
                    sh(measureCmd("validate:fmt", "setup", "cargo fmt --all -- --check"))
                    sh(measureCmd("validate:clippy", "compile", "cargo clippy --workspace --all-targets -- -D warnings"))
                    sh(measureCmd("validate:build", "compile", "cargo build --workspace"))
                    sh(measureCmd("validate:compile-tests", "compile", "cargo test --no-run --workspace"))
                }
            }

            stage("fast (unit and contract)") {
                // Only strictly isolated fixtures/tools without shared state, containers,
                // or ports run in parallel. All Rust targets are pre-compiled in validate.
                parallel {
                    branch("rust-fast-unit-and-contract") {
                        sh(
                            measureCmd(
                                "fast (unit and contract)",
                                "execution",
                                "cargo test --workspace --lib --bins " + listOf(
                                    "--test authorization_isolation",
                                    "--test hsp314_cedar_artifact_schema",
                                    "--test hsp314_no_embedded_engine_sbom",
                                    "--test outbox_flow",
                                    "--test planned_isolation",
                                    "--test architecture_fitness",
                                    "--test capsule_contract",
                                    "--test hrn_schema_contract",
                                    "--test trust_policy_contract",
                                    "--test risk_contract",
                                    "--test reachability_contract",
                                    "--test reactive_contract",
                                    "--test simulation_contract",
                                    "--test base_contract",
                                    "--test hsp92_result_contract",
                                    "--test hsp92_conformance",
                                    "--test investigator_contract",
                                    "--test deterministic_contract",
                                    "--test freshness_contract",
                                    "--test hub_contract",
                                    "--test m9_uat",
                                    "--test har01_cas_contract",
                                    "--test hsp104_reclaim_contract",
                                    "--test ci_suites",
                                    // HSP-457.8 (CLI cut): the thin terminal client
                                    // contract tests, against its own loopback
                                    // stub server: no container, no shared state.
                                    "--test hodei_artifacts_cli_contract",
                                    // HSP-456: the guard of the comments of the code. It
                                    // reads every .rs file of src/, tests/ and crates/
                                    // with its own lexer and fails when a comment is
                                    // in Spanish. It is a file scan: no container, no
                                    // port, no shared state.
                                    "--test code_comments_english",
                                    "--test compose_smoke_contract",
                                    "--test test_affected_selection",
                                    "--test evidence_contract",
                                    "--test graph_projection",
                                    "--test ledger_metrics",
                                    "--test hrn_migration",
                                    "--test hrn_parity",
                                    "--test module_tree",
                                    "--test scale_model",
                                    "--test standards_contract",
                                    "--test hsp93_counterfactual",
                                    "--test hsp116_parity_suite",
                                    // HSP-401: la sesion de lectura nativa y su doble de
                                    // transporte con contadores, en proceso sobre el
                                    // localhost, sin contenedores.
                                    "--test hsp401_read_session_transport",
                                    // HSP-406: el resume frio verifica el staging por
                                    // stream. La mitad offline (contador de memoria con
                                    // allocator contable, mutacion y offset en el
                                    // almacen de ficheros; ACK perdido y cancelacion en
                                    // el registro) corre aqui, sin contenedores.
                                    "--test hsp406_staging_resume_stream",
                                    "--test hsp406_resume_parity",
                                    // HSP-405: la lectura verificada (LST-03), en proceso sobre
                                    // el doble nativo con contadores de bytes y operaciones;
                                    // corrupcion determinista y control de pre-verificacion.
                                    "--test hsp405_verified_read",
                                    // HSP-410: GET y Range de Raw por el lector comun verificado
                                    // (LST-04B), en proceso sin grafo; la mayor peticion unica a
                                    // la fuente es un numero y las condiciones HTTP se conservan.
                                    "--test hsp410_raw_verified_read",
                                    // HSP-411: las descargas APM hosted/proxy y los blobs HF por
                                    // el lector comun verificado (LST-04C), en proceso sin grafo
                                    // ni contenedores; una sesion nativa por lectura, la integridad
                                    // del objeto actual antes del primer byte, y el dialecto
                                    // Range/ETag y el singleflight de validacion intactos.
                                    "--test hsp411_apm_hf_verified_read",
                                    // HSP-413: el mantenimiento mueve contenido y no lo retiene
                                    // (LST-08B): reparacion y migracion sobre stores con contador,
                                    // en proceso sobre contenido de varios MiB, sin contenedores.
                                    "--test hsp413_maintenance_bounded_transfer",
                                    // HSP-418: migracion verificable a un segundo destino por
                                    // referencia (LST-15): dos stores pequenos en proceso, el
                                    // journal y el ledger en memoria; switch/rollback/retirada
                                    // con contador de materializaciones, holds y decision
                                    // explicita de tiering, sin contenedores.
                                    "--test hsp418_storage_migration_tiering",
                                    // La vertical de los planes de niveles y las
                                    // operaciones reanudables: el plan que fija el
                                    // operador no coloca nada, la colocacion confirma
                                    // plan y version, respeta los holds, jamas
                                    // implica retire y distingue fases; la identidad
                                    // de cada operacion es persistida (el mismo
                                    // cuerpo es la misma operacion) y la consulta es
                                    // por cuenta. Dos stores pequenos en proceso,
                                    // journal y ledger en memoria; sin contenedores.
                                    "--test hsp457_6_storage_operations",
                                    // El journal de ubicaciones y la identidad del destino
                                    // declarado: el arranque prueba que las filas colocadas
                                    // pertenecen al destino que va a servir, y una
                                    // reconfiguracion que nombrara otro lugar se rechaza
                                    // nombrando la razon, con el origen intacto. Tres stores
                                    // pequenos en proceso y el journal en memoria; sin
                                    // contenedores.
                                    "--test hsp425_journal_identity",
                                    // El mantenimiento con limites reales y una
                                    // transferencia comun: una apertura rota como se
                                    // rompe una red nunca degrada a lectura
                                    // materializada (el get completo prohibido es un
                                    // numero), el techo va antes que la verificacion
                                    // del destino y vive durante la lectura, la
                                    // restauracion sin re-ruta y los turnos de la
                                    // clase de mantenimiento compartidos. En proceso,
                                    // sin contenedores.
                                    "--test hsp429_maintenance_limits",
                                    // HSP-417: el manifiesto autenticado de integridad por
                                    // fragmentos para Range (LST-14), en proceso sobre el doble
                                    // contable de la fuente; la amplificacion acotada de un Range
                                    // pequeno es un numero y las corrupciones se rechazan antes
                                    // de emitir bytes.
                                    "--test hsp417_range_integrity_manifest",
                                    // HSP-441: la lectura por fragmentos con manifiesto
                                    // autenticado, en proceso sobre un generador virtual: un
                                    // artefacto de mas de dos gibibytes se sirve con un solo
                                    // bloque de memoria extra y sin disco temporal, y un
                                    // cambio conjunto de bloque y hash se rechaza antes de
                                    // emitir bytes. Sin contenedores.
                                    "--test manifest_fragments",
                                    // HSP-416: la cache caliente local de contenido
                                    // verificado por digest (LST-13), opt-in, en proceso
                                    // sobre el doble contable de la fuente; el oraculo es
                                    // un numero (dos lecturas, un GET), la revocacion no
                                    // queda anulada por un hit y la perdida de la cache
                                    // es frio, nunca error. Sin contenedores.
                                    "--test hsp416_hot_cache",
                                    // HSP-415: el diagnostico del coste real del data plane
                                    // (LST-12): los contadores existentes agregados en un
                                    // snapshot legible, con vocabulario de etiquetas acotado
                                    // y consejo que solo cita contadores medidos; en proceso
                                    // y determinista, sin contenedores.
                                    "--test hsp415_data_plane_diagnostic",
                                    // HSP-415: la ocupacion cero tras cancelacion (AC#1):
                                    // la escritura cancelada devuelve slot y reserva al
                                    // plano conjunto; el pulso lo muestra en calma. En
                                    // proceso, sin contenedores.
                                    "--test hsp415_budget_cancellation",
                                    // El spool verificado escribible,
                                    // finito y operativo en los perfiles reales: la
                                    // descarga de 2 MiB bajo un rootfs de solo lectura
                                    // (simulado con un fichero donde el CAS no puede
                                    // crearse), el techo finito por defecto y la
                                    // aritmetica de permits por bloques que no rechaza
                                    // tamanos soportados. En proceso, sin contenedores.
                                    "--test hsp422_verified_spool",
                                    // La propiedad de la lectura: la
                                    // lectura acotada nunca supera lo
                                    // que su reserva nombra (fuente que
                                    // miente en la longitud, small y
                                    // spool), el serving del spool
                                    // abierto una sola vez por
                                    // descriptor probado y la reserva
                                    // ligada al ultimo dueno de los
                                    // bytes. En proceso, sin
                                    // contenedores.
                                    "--test hsp423_read_ownership",
                                    // La propiedad de la escritura multipart: el
                                    // incremento entra acotado por la reserva del
                                    // trozo en construccion y la espera de un trozo
                                    // es duena de su worker (la espera vencida para
                                    // y reconcilia antes de dar el veredicto),
                                    // contra un banco en proceso que cuelga el
                                    // trozo en una conexion real. En proceso, sin
                                    // contenedores; el tiempo lo avanza el reloj de
                                    // prueba, no la pared.
                                    "--test hsp424_multipart_ownership",
                                    // La publicacion CAS honesta: el doble S3 en proceso
                                    // que ignora la condicion, conserva el stamp tras
                                    // corrupcion del contenido y pierde el acuse de la
                                    // escritura; el settle mira al destino, comprueba
                                    // por bytes donde no hay evidencia autentica, no
                                    // deriva una segunda copia y el veredicto tipado se
                                    // lee en contadores. En proceso, sin contenedores.
                                    "--test hsp428_cas_publication",
                                    // La evidencia y el staging de la publicacion: la
                                    // verificacion hashea en vuelo (el objeto nunca entra
                                    // entero en el proceso), el sello del proveedor deja
                                    // de decidir el veredicto y el staging vive hasta
                                    // que la publicacion tiene veredicto terminal; la
                                    // limpieza se cuenta como un resultado distinto.
                                    // En proceso, sin contenedores.
                                    "--test hsp428_evidence_and_staging",
                                    "--test hsp428_staging_cleanup_accounting",
                                    "--test hsp428_verification_by_bytes",
                                    // El mapeo del origen sobre el destino que la
                                    // peticion eligio y la igualdad acreditada de un
                                    // digest: en proceso, sin grafo ni contenedores.
                                    "--test hsp434_migration_mapping",
                                    "--test hsp123_migration_pure",
                                    "--test hsp124_quota_pure",
                                    "--test hsp134_risk_facts",
                                    // HSP-476: el informe contextual separado y su contrato
                                    // tipado; tablas puras sin estado compartido.
                                    "--test contextual_risk_facts",
                                    "--test risk_context_contract",
                                    // HSP-321 tramo j (HSP-152): exchange OIDC de trusted publishers contra un emisor falso en proceso.
                                    "--test hsp321j_publishers_exchange",
                                    // HSP-385: el fixture de la consola es la segunda verdad de la
                                    // matriz de capacidades, y esta comprobacion lo ata a la
                                    // verdad del backend (los formatos declarados, las celdas
                                    // que el release no sirve y la acreditacion).
                                    "--test hsp385_console_fixture",
                                    // La superficie de la consola web: el documento que
                                    // sirve el binario, la configuracion del runtime que
                                    // lleva y los paths de la API que el documento nunca
                                    // captura. En proceso, sin contenedores.
                                    "--test console_surface",
                                    // HSP-372: subregistro MCP probado en memoria, sin Dgraph ni servicios externos.
                                    "--test hsp372_mcp_registry",
                                    // HSP-380: el espejo del registro oficial de MCP, con su upstream
                                    // en proceso, su catalogo en memoria y la allowlist de egress.
                                    "--test hsp380_mcp_mirror",
                                    // HSP-383: el grupo de los catalogos MCP, la vista del mismo
                                    // dialecto sobre el privado y el espejo, con su colision
                                    // identificada, su aislamiento y su paginacion determinista.
                                    "--test hsp383_mcp_group",
                                    // HSP-387: la marcha de paginas por identidad de los tres
                                    // listados MCP (privado, espejo y grupo), medida con un
                                    // catalogo que cuenta lo que entrega y fiel al tope del
                                    // almacen real.
                                    "--test hsp387_mcp_pagination",
                                    // HSP-394: el isLatest de los listados MCP habla de los
                                    // nombres de la pagina, y la marcha de una peticion se
                                    // acota por presupuesto de filas examinadas, con el
                                    // cursor coherente al corte y las lecturas agrupadas
                                    // del espejo; medida con el catalogo sonda.
                                    "--test hsp394_mcp_islatest_bounded",
                                    // HSP-457: el plano servido por el router y el documento
                                    // derivado se comparan en ambas direcciones, sin
                                    // contenedores: el extractor lee el fuente de las
                                    // funciones de produccion del router, resuelve las
                                    // constantes de ruta desde sus ficheros y falla
                                    // cerrado ante cualquier ruta que no interprete.
                                    "--test hsp457_1_route_catalog_contract",
                                    // HSP-457.3: la configuracion declarada del
                                    // repositorio de catalogo y la cola de revision
                                    // del espejo, probadas en memoria (catalogo con
                                    // la escritura versionada que decide la tienda
                                    // real y upstream del espejo en proceso).
                                    "--test hsp457_3_catalog_configuration",
                                    // HSP-457.8: las actions del descubrimiento de
                                    // capacidades contra el cable real, en memoria:
                                    // cada operacion del contrato anunciada una vez,
                                    // con la puerta que el router corre y los limites
                                    // que el servidor aplica de verdad.
                                    "--test hsp457_8_capabilities_actions",
                                    // HSP-457.8: el endpoint JSON-RPC de las
                                    // herramientas MCP contra el router real, en
                                    // memoria: tools/list emparejada con el contrato
                                    // servido en ambas direcciones, el catalogo sin
                                    // mutaciones, la llamada detras de la credencial
                                    // de la casa con la decision delegada al gate del
                                    // handler, y el protocolo JSON-RPC por sus codigos.
                                    "--test hsp457_8_mcp_tools",
                                    // HSP-457.5 primer corte: el historial durable de
                                    // auditoria y el estado de su fuente sobre el
                                    // router real, en memoria: solo la cuenta del
                                    // solicitante, claimed jamas entregado, cursor
                                    // honesto y desconocidos declarados.
                                    "--test hsp457_5_audit_events",
                                    // HSP-457.5: el uso de transferencias ya
                                    // registrado sobre el router real, en
                                    // memoria: el GET Raw completo suma bytes
                                    // y completed aparte de authorized, el
                                    // drop a mitad suma cancelled con bytes
                                    // parciales, HEAD nunca suma started, y
                                    // otra cuenta ve su vacio honesto con la
                                    // cobertura declarada.
                                    "--test hsp457_5_artifact_usage",
                                    // HSP-457.5: la valoracion contextual de
                                    // riesgo por lectura sobre el router real,
                                    // en memoria: lo no medido desconocido en
                                    // las tres dimensiones con contadores null,
                                    // lo medido solo en dependencia, el sujeto
                                    // ajeno sin lectura de su tenant, y jamas
                                    // una exposicion inventada.
                                    "--test hsp457_5_risk_assessments",
                                    // HSP-457.5 AC4: las observaciones runtime ya
                                    // admitidas sobre el router real, en memoria:
                                    // 401 anonimo antes que el selector, 400 sin
                                    // selector valido y 503 sin el contexto de
                                    // evidencia cableado (ajeno u propio, sin
                                    // oraculo); la proyeccion completa vive en el
                                    // modulo y en la IT contra Dgraph.
                                    "--test hsp457_5_runtime_observations",
                                    // HSP-498: tenant observability reads gated per identity by a
                                    // wired Cedar authorizer, over the real router with in-memory
                                    // doubles; no container and no shared state, so it runs fast.
                                    "--test hsp498_observability_cedar",
                                    // HSP-578: the production bearer JWT authenticator
                                    // resolves the IAM authority (same resolver as
                                    // login/session) over the real gate stack, in-process.
                                    "--test hsp578_bearer_iam_it",
                                    // Two pre-existing in-memory targets the ci_suites guard
                                    // found unregistered.
                                    "--test hsp469_coverage",
                                    "--test ingestion_contract",
                                    // Login, sesion, administracion IAM, PassRole y
                                    // provision de roles, y el contrato de entrega
                                    // de auditoria. Todos corren en proceso: los
                                    // de HTTP usan un IdP fixture y dobles en memoria
                                    // sobre loopback efimero, y el de auditoria es
                                    // memoria pura contra el receptor simulado. Sin
                                    // Dgraph, sin Podman y sin puertos compartidos,
                                    // igual que el exchange de publishers y el
                                    // bearer de HSP-578 que ya corren aqui.
                                    "--test hsp570_oidc_login_it",
                                    "--test hsp571_session_it",
                                    "--test hsp572_iam_admin_it",
                                    "--test hsp574_passrole",
                                    "--test audit_delivery_contract",
                                    "--test hsp579_role_provisioning_it",
                                ).joinToString(" "),
                            )
                        )
                    }
                    branch("contract (openapi)") {
                        // Pinned local lint of the served contract and its exact byte identity.
                        sh(measureCmd("contract (openapi)", "execution", "bash scripts/check-openapi.sh"))
                    }
                    branch("contract (helm chart)") {
                        // The chart contract runs in the lane of the repo,
                        // once and green: renders, fixtures, shared pins and
                        // the Garage reconciler against the admin API double.
                        // Render-only, it never touches a cluster; exit 77
                        // says a tool is missing (NOT_RUN, not fail).
                        sh(measureCmd("contract (helm chart)", "setup", "bash scripts/test-helm-chart.sh"))
                    }
                    branch("scripts (python contracts)") {
                        // Isolated Python planner and test-cost-history contract tests.
                        sh(
                            measureCmd(
                                "scripts (python contracts)",
                                "execution",
                                "python3 -m unittest discover -s scripts -p 'test_*.py'",
                            )
                        )
                    }
                    branch("scripts (installer suite)") {
                        // The shell suite of the installer of the release: it
                        // builds a signed bundle with an ephemeral key, without
                        // network and without containers, and it proves that
                        // the installer accepts the bundle and rejects the
                        // tampered ones. It fails loudly, so a broken
                        // installer stops the pipeline here.
                        sh(
                            measureCmd(
                                "scripts (installer suite)",
                                "execution",
                                "bash scripts/test-install.sh",
                            )
                        )
                    }
                }
            }

            stage("fast doctests") {
                timestamps {
                    sh(measureCmd("fast doctests", "execution", "cargo test --workspace --doc"))
                }
            }

            stage("integration (database)") {
                timestamps {
                    // Isolated in-process suites without Dgraph/Podman/shared ports:
                    // binaries are pre-compiled in validate and run with default thread parallelism.
                    sh(
                        measureCmd(
                            "integration (database)",
                            "execution",
                            "cargo test --workspace " + listOf(
                                "--test dgraph_profile_failclosed",
                                "--test backend_selection_failclosed",
                                "--test hsp104_gc_service",
                                "--test hsp174_gc_census_cache",
                                "--test hsp192_gc_coordinated_pass",
                                "--test hsp210_idempotent_import",
                                "--test hsp211_projection_reconcile",
                                "--test hsp212_cutover_rehearsal",
                                "--test hsp166_dataset",
                                "--test intelligence_oracle",
                                "--test slsa_contract",
                                "--test trust_chain_contract",
                            ).joinToString(" "),
                        )
                    )
                }
            }

        // Los `*_it` de Dgraph de las slices HSP-187 a HSP-220 (HSP-209 y
        // HSP-192 siguen en su sitio de "integration (database)"). Cada
        // target se salta a si mismo (exit 0) sin HODEI_GRAPH_IT_ENDPOINT,
        // asi que el primer paso declara NOT_RUN de forma visible y deja
        // target/uat/dgraph-it-status.txt: un salto no se hace pasar por
        // verde. Con el endpoint exportado corren contra el Zero+Alpha de
        // deploy/dgraph/compose.yaml. Un solo hilo: las claves propias se
        // leen por membresia sobre el alpha compartido.
        stage("integration (dgraph)") {
            // The evidence of this stage is written in the root of this run
            // and read from it: the producers and the consumers of a run
            // agree, and two runs do not write over each other.
            withEnv(uatEnv) {
            timestamps {
                lock(
                    resource = "dgraph-alpha",
                    reason = "exclusive Dgraph Zero+Alpha instance and shared ACL namespaces",
                ) {
                    sh("bash scripts/dgraph-it-gate.sh")
                    sh(
                        measureCmd(
                            "integration (dgraph):core",
                            "execution",
                            "cargo test --workspace " + listOf(
                        "--test hsp189_dgraph_graph_it",
                        "--test hsp189_upsert_probe_it",
                        // HSP-334: the guard's retry budget carries a full thundering herd
                        // (one scope) and a wide disjoint burst (one guard each) without
                        // shedding a writer as RetryExhausted: the 503s of publication at
                        // scale are not the guard's exhaustion.
                        "--test hsp334_guard_contention_it",
                        "--test hsp198_quota_dgraph_it",
                        // La cuota durable de una cuenta: una autoridad para los bytes
                        // almacenados, compartida por las replicas y viva tras el reinicio.
                        "--test hsp439_quota_durable_it",
                        // HSP-497: the CAS commit and the durable quota charge reconcile
                        // through a digest-keyed receipt; gated on HODEI_GRAPH_IT_ENDPOINT
                        // and skipped visibly (exit 0) when it is not set, like the rest
                        // of this lane.
                        "--test hsp497_quota_cas_dgraph_it",
                        "--test hsp199_dgraph_frontier_it",
                        "--test hsp200_dgraph_bounded_it",
                        "--test hsp201_sessions_dgraph_it",
                        "--test hsp202_dgraph_failclosed_it",
                        "--test hsp202_dgraph_impact_it",
                        // La reevaluación selectiva lee los deltas reales del
                        // ledger con convergencia de cursor; sin entorno se
                        // salta a sí misma (exit 0) como el resto del stack.
                        "--test hsp478_selective_reeval_it",
                        "--test hsp203_trust_ledger_dgraph_it",
                        "--test hsp204_dgraph_reachability_it",
                        "--test hsp205_intents_dgraph_it",
                        "--test hsp206_dgraph_investigation_it",
                        "--test hsp208_simulation_dgraph_it",
                        "--test hsp314_dgraph_risk_facts_it",
                        "--test hsp314_f3b0_dgraph_ports_it",
                        // HSP-318: the retired M3 and M7 UATs, rewritten on Dgraph.
                        "--test hsp318_m3_promotion_dgraph_it",
                        // HSP-151 / HSP-321: the policy lifecycle (revisions, CAS head, events) on Dgraph.
                        "--test hsp321d_policy_lifecycle_dgraph_it",
                        "--test hsp318_m7_simulation_dgraph_it",
                        "--test hsp314_p2_dgraph_schema_it",
                        "--test hsp314_graph_risk_facts_it",
                        "--test hsp314_graph_evidence_reader_it",
                        "--test hsp314_f3b2_reactor_dgraph_it",
                        // HSP-321 tramo g: the policy a head activates is the one the plane applies, per account.
                        "--test hsp321g_policy_applied_dgraph_it",
                        // HSP-321 tramo h: ABAC por etiquetas de recurso en los puntos de decision reales + ManageRepositoryTags.
                        "--test hsp321h_abac_wired_dgraph_it",
                        // HSP-321 tramo i: admision de evidencias en la publicacion (HSP-153) por el router real.
                        "--test hsp321i_admission_dgraph_it",
                        // HSP-322 tramo 1 (HSP-166): look-alike (typosquat) gate on hosted npm publication, by the real router.
                        "--test hsp322a_typosquat_dgraph_it",
                        // HSP-322 tramo c (HSP-161): Dependency Freeze (immutable view + GC pin) by the real router, Cedar, GC and Dgraph.
                        "--test hsp322c_dependency_freeze_dgraph_it",
                        // HSP-322 tramo d (HSP-165): repository time machine (read-only diff of two freezes) by the real router, Cedar, GC and Dgraph.
                        "--test hsp322d_time_machine_dgraph_it",
                        // HSP-322 tramo e: hold/GC reads are paged to exhaustion, never silently truncated (>1000 holds, real Dgraph).
                        "--test hsp322e_holds_paged_dgraph_it",
                        // HSP-322 tramo f (HSP-164): self-healing of one CAS blob from a configured, digest-verified source, by the real router, Cedar and Dgraph.
                        "--test hsp322f_self_healing_dgraph_it",
                        // HSP-322 tramo h (HSP-163): verified migration of blobs between two content backends (copy, re-hash, never delete the origin), by the real router, Cedar, GC and Dgraph.
                        "--test hsp322h_storage_migration_dgraph_it",
                        // HSP-323 tramo h (HSP-113 AC3): logical deletion of an asset (Cedar DeleteAsset, 404 across accounts, idempotent, fail closed) keeps search, download and GC (holds) consistent, by the real router, Cedar, GC and Dgraph.
                        "--test hsp323h_asset_delete_dgraph_it",
                        // HSP-323 tramo i (HSP-37): execution receipt exported from a REAL pinned PipelineK run, linked to the artifact by exact identity after re-hashing its bytes (idempotent, independent per run, no secrets, Cedar IngestExecutionReceipt, per account), by the real router, Cedar, GC and Dgraph.
                        "--test hsp323i_pipelinek_receipt_dgraph_it",
                        // The authenticated provenance contract: signed fixture statements admitted through the chain against the pinned producer trust, projected onto produced/used_source/triggered, idempotent redelivery, refusals that write nothing, and the declared receipt untouched. Gated like every Dgraph IT.
                        "--test provenance_contract_dgraph_it",
                        // HSP-322 tramo g (HSP-167): rollback/freeze protection of the signed apt proxy index (persisted mark, fail-closed ledger, Cedar-gated reset), by the real router, OpenPGP and Dgraph.
                        "--test hsp322g_mirror_metadata_dgraph_it",
                        // HSP-324 (HST-9): mirror key rotation window with a cutoff (server clock), retired-key refusal with its own code, default max_metadata_age_secs, strict apt settings, by the real router, OpenPGP and Dgraph.
                        "--test hsp324_mirror_key_rotation_dgraph_it",
                        // HSP-325 (HST-10): location journal per digest with lease and monotonic fencing, reads that follow the journal and verified, reversible retirement of the origin (destination re-read and hashed, no hold of any scope, rollback; races with GC and repair), by the real router, Cedar, GC, repair and Dgraph.
                        "--test hsp325_location_journal_dgraph_it",
                        // HSP-326 (HST-11): read-only tiering advisor (tier per digest citing size/age/references/cost, missing facts declared, no write, Cedar ExploreStorageTiering before any read, 404 across accounts, bounds, fail closed), by the real router, Cedar, GC and Dgraph.
                        "--test hsp326_tiering_advisor_dgraph_it",
                        // HSP-321 tramo k (HSP-160): POST /passports/verify with roots pinned by the operator (windows, algorithms, canonical bytes, audience, revocation, bounded cost), by the real router, Cedar and Dgraph.
                        "--test hsp321k_passport_verify_dgraph_it",
                        // HSP-322 tramo 2 (HSP-161): publication freeze on hosted npm/raw, dedicated Cedar action, by the real router.
                        "--test hsp322b_freeze_dgraph_it",
                        // HSP-457.3: la edicion condicional de la configuracion del
                        // repositorio la decide la version durable del grafo (la
                        // espera desfasada es un 412 del almacen y no escribe nada),
                        // con la vista redactada y los writers de freeze existentes
                        // llevando la misma espera, sobre el router real y Dgraph.
                        "--test hsp457_3_catalog_configuration_dgraph_it",
                        // La vertical de la evidencia original y la consulta de
                        // conocimiento: la admision por perfil de productor sobre
                        // contenido ya almacenado, la proyeccion de la relacion
                        // acreditada, la consulta acotada con sus cinco dimensiones
                        // y la continuacion por cursor, y la cita que resuelve al
                        // registro original, sobre el router real, Cedar real y
                        // Dgraph real.
                        "--test evidence_knowledge_vertical_dgraph_it",
                        // HSP-457.5 AC4: la lectura de las observaciones runtime
                        // admitidas (HSP-475) sobre Dgraph real en laboratorio
                        // PROPIO: observado con digest/instante/TTL correctos,
                        // expirada declarada expirada (nunca retirada), retirada
                        // fuera de los vigentes, sin inventario nunca complete y
                        // ajeno en vacio honesto, por el router real.
                        "--test hsp457_5_runtime_observations_dgraph_it",
                        // HSP-475 (corte de aceptacion): el inventario de
                        // despliegues contra el cluster real hodei-lab,
                        // gated por HSP475_K8S_IT=1; sin la puerta imprime
                        // NOT_RUN y pasa, como el resto del carril gated.
                        // Su parte 3 usa el endpoint Dgraph si se ofrece.
                        "--test hsp475_deployment_inventory_it",
                        // HSP-475 (corte de aceptacion): el camino Cedar
                        // withheld_edges sobre el nodo nuevo deployment/…,
                        // por el router real, Cedar real y Dgraph real en
                        // laboratorio PROPIO; sin endpoint se salta a si
                        // misma (SKIP visible) como el resto del stack.
                        "--test hsp475_cedar_withheld_it",
                        // La simulacion y el contrafactual: la pregunta de
                        // hipotesis tipadas sobre el mundo proyectado, el
                        // manifiesto de la UNA ejecucion, la union con la causa
                        // bajo un sello comun, la baseline honesta y la prueba
                        // de no mutacion (huella de estado y marca de agua
                        // identicas antes y despues), sobre el router real,
                        // Cedar real y Dgraph real.
                        "--test hsp457_7_simulation_counterfactual_dgraph_it",
                        // La vertical de planes de niveles y operaciones
                        // reanudables sobre el binding real: la identidad
                        // persistida en el grafo sobrevive al reinicio y
                        // deduplica el mismo cuerpo entre boots, una fila
                        // dicha y abandonada se retoma antes de la primera
                        // respuesta, y la colocacion confirma el plan, mueve
                        // los bytes verificandolos y deja el origen intacto,
                        // con el router real, Cedar real y Dgraph real.
                        "--test hsp457_6_storage_operations_dgraph_it",
                        // HSP-321 tramo j: trusted publishers (HSP-152) de extremo a extremo por el router real y Dgraph.
                        "--test hsp321j_publishers_dgraph_it",
                        // HSP-320 tramo 1: two independent nodes over one Dgraph; a revocation by A stops B within the watermark lease, fail-closed on partition.
                        "--test hsp320a_trust_invalidation_it",
                        "--test hsp314_f3b3_reactor_wiring_it",
                        "--test hsp323_reaction_status_it",
                        // HSP-151 / HSP-321: the Policy Studio API over the real binary and Dgraph.
                        "--test hsp151_policy_studio",
                        // HSP-78 AC1/AC2: the real binary is SIGKILLed at exact points of the cycle (gate in front of Dgraph).
                        "--test hsp323_reaction_crash_it",
                        "--test hsp314_f3c_investigation_wiring_it",
                        "--test hsp220_drain_outbox_it",
                        // La entrega durable de auditoria: su IT de reinicio mata y
                        // relanza el alpha de un laboratorio PROPIO (nunca toca el
                        // servidor compartido) y comprueba que la entrega se recupera
                        // sin duplicar efectos y sin tocar la evidencia de la otra
                        // cuenta. Sin el guard del carril propio se salta a si misma
                        // de forma visible, como el resto del stack.
                        "--test hsp472_audit_outbox_it",
                        // HSP-457.5 primer corte: la lectura del historial durable
                        // sobre Dgraph real en laboratorio PROPIO: paginas por
                        // cursor de una sola cuenta, estados reales (claimed no es
                        // delivered) y la cola detras de la fuente de observabilidad.
                        "--test hsp457_5_audit_events_dgraph_it",
                        "--test hsp314_surface_probe",
                        // HSP-314 F4 S3: catalogo y formatos sobre Dgraph real (la paridad
                        // con el motor embebido, retirado, es ya una asercion directa).
                        "--test hsp187_catalog_dgraph_it",
                        "--test hsp190_oci_catalog_dgraph_it",
                        "--test hsp191_maven_dgraph_it",
                        "--test hsp193_npm_dgraph_it",
                        "--test hsp194_pypi_dgraph_it",
                        "--test hsp195_apt_dgraph_it",
                        "--test hsp196_proxy_dgraph_it",
                        "--test hsp197_yum_dgraph_it",
                        "--test hsp207_capsule_dgraph_it",
                        "--test hsp304_formats_dgraph_it",
                        // HSP-314 P5: la busqueda del perfil de grafo sirve el canal
                        // de confianza, el estado de confianza y el texto; la suite de
                        // superficie corre sobre el cableado productivo del arranque.
                        "--test hsp314_p5_search_dgraph_it",
                        "--test hsp113_search_e2e",
                        // HSP-314 P2: the IAM and policy circuits over the graph profile,
                        // now that the Cedar schema has a Dgraph store.
                        "--test http_contract",
                        "--test policy_circuits",
                        "--test production_auth",
                        "--test bootstrap_integration",
                        "--test hsp314_p2_graph_schema",
                    ).joinToString(" ") + " -- --test-threads=1",
                            skipStatusFile = "$uatRunRoot/dgraph-it-status.txt",
                        )
                    )
                // HSP-378: el perfil Packslip (release/v1) con el cliente real `mise`
                // 2026.12.1 y la herramienta de referencia `packslip` 1.11.6: la lista de
                // releases firmada por el publisher, la lista de aprobacion firmada por
                // el stamper y el bundle firmado por el fabricante, con tres claves
                // reales y distintas, sobre Dgraph real.
                //
                // El target va en su propio comando, y no en la lista de la etapa, por
                // una razon: necesita el toolchain del laboratorio (el cliente `mise` y
                // la herramienta de referencia), que vive fuera del repositorio. La
                // etapa exporta el toolchain y `HODEI_REQUIRE_IT=1`: sin el toolchain
                // el target **falla** en lugar de saltarse, porque una etapa que
                // declara RUN sin ejecutar ninguna asercion de packslip no dice nada.
                // Sin alpha del catalogo no hay IT que correr, y el gate de arriba ya
                // ha declarado NOT_RUN.
                //
                // La deteccion del laboratorio es una sola (F5) y tiene **dos**
                // predicados: el toolchain del cliente esta, y el alpha del catalogo
                // esta. El gate, este target y el propio test preguntan al mismo
                // script (`scripts/packslip-lab.sh`), y el codigo de salida dice cual
                // de las dos falta: sin alpha el target se salta a si mismo (NOT_RUN,
                // el codigo 2), y sin toolchain corre y falla (HODEI_REQUIRE_IT=1, el
                // codigo 3). Los mensajes nombran el directorio que se busco, porque
                // un mensaje que dice que el laboratorio no esta y no donde se busco
                // manda a buscar a todas partes.
                //
                // El `skipStatusFile` es el del packslip y no el del dgraph: su
                // semantica es la del target de packslip (RUN cuando el target puede
                // correr de verdad, NOT_RUN cuando no), y lo escribe el gate con la
                // misma decision que este target.
                    sh(
                        measureShellCmd(
                            "integration (dgraph):packslip",
                            "execution",
                            "bash scripts/packslip-lab.sh \"${packslipToolchain}\" || code=\$?; if [ \"\${code:-0}\" = 2 ]; then echo \"NOT_RUN: the alpha of the catalog is not there: the packslip target proves nothing; the toolchain of the client was searched at ${packslipToolchain}\"; exit 0; fi; export HODEI_REQUIRE_IT=1; export HODEI_PACKSLIP_TOOLCHAIN=\"${packslipToolchain}\"; cargo test --workspace --test hsp378_packslip_e2e -- --test-threads=1 --show-output",
                            skipStatusFile = "$uatRunRoot/packslip-it-status.txt",
                        )
                    )
                // HSP-314 F4 S2a: las suites de comportamiento migradas al harness del
                // perfil de grafo (tests/support/graph_profile.rs): el binario (o el
                // `bootstrap` en proceso) arranca sobre `RUN_MODE=dgraph` y cada despliegue
                // crea y borra su propio namespace ACL del alpha. Sin
                // HODEI_GRAPH_IT_ENDPOINT (+ _USER/_PASSWORD/_ADMIN) se saltan a si mismas
                // (exit 0) y el gate de arriba declara NOT_RUN.
                    sh(
                        measureCmd(
                            "integration (dgraph):behavior",
                            "execution",
                            "cargo test --workspace " + listOf(
                        // HSP-314 F4 S7: the four suites that used to seed the embedded
                        // engine now deploy their own namespace on the graph profile.
                                                                                                                        "--test hsp112_pypi_cli",
                        "--test admin_surface",
                        "--test iam_scope",
                        // HSP-314 P4: the three suites that measured a defect of the graph
                        // profile (lost npm packument update, double 413 of two concurrent
                        // quota uploads, Go module paths with the `!` case escape).
                        "--test hsp111_npm_e2e",
                        "--test hsp121_go_e2e",
                        "--test hsp124_quota_e2e",
                        // HSP-314 P3: the proxy cache, the virtual group and the
                        // namespaces policy (they reconfigure repositories) and the
                        // garbage collection over the graph profile: the platform-wide
                        // pass is claimed and paged by account, never a global scan.
                        "--test hsp104_gc_e2e",
                        "--test hsp107_proxy_cache_e2e",
                        "--test hsp108_group_e2e",
                        "--test hsp143_namespaces_e2e",
                        // HSP-314 F4 S2b (A'): las suites en proceso (bootstrap con
                        // `Workdir`) y la readiness con fakes.
                        "--test capsule_read",
                        "--test hsp222_search_cursor_surface",
                        "--test hsp243_user_guides_recipes",
                        "--test hsp292_readiness_timeout",
                        "--test hsp237_graph_readiness",
                        "--test iam_audit",
                        "--test playground_isolation",
                    ).joinToString(" ") + " -- --test-threads=1",
                            skipStatusFile = "$uatRunRoot/dgraph-it-status.txt",
                        )
                    )
                // HSP-314 F4 S2c-seed: las suites que sembraban el motor embebido,
                // ahora sembradas por el catalogo real de Dgraph (tests/support/
                // graph_profile.rs, graph_risk.rs). Hugging Face y formatos
                // (siembra de repositorios y publicaciones), el dialecto APM
                // alojado con protocolo y cliente nativo (HSP-371),
                // readiness con el alpha
                // cortado en caliente (HSP-237), marcas de las politicas IAM, las
                // consultas de investigacion y la frescura del ledger, y los hechos
                // de riesgo y el ciclo CVE sobre el ledger de deltas de Dgraph.
                //
                // Las modalidades nuevas de diciembre van aqui por la misma
                // razon que el resto: cada una siembra su repositorio en el
                // catalogo real de Dgraph y lo lee por el cliente real, asi que
                // sin un alpha vivo no hay nada que certificar y la suite se
                // saltaria a si misma.
                    sh(
                        measureCmd(
                            "integration (dgraph):seeded",
                            "execution",
                            "cargo test --workspace " + listOf(
                        "--test hsp218_hf_client",
                        "--test hsp371_apm_hosted_it",
                        // HSP-379: el proxy del dialecto APM (el cliente `apm` real
                        // instala por el proxy contra un segundo Hodei y otra vez
                        // desde la cache con el upstream caido).
                        "--test hsp379_apm_proxy",
                        // HSP-382: el grupo del dialecto APM (el cliente `apm` real
                        // instala una raiz interna y una dependencia de proxy por
                        // el grupo, y otra vez con la cache del cliente vacia y el
                        // upstream caido; el grupo nunca publica).
                        "--test hsp382_apm_group",
                        // HSP-363: el grupo de Cargo con indice sparse compuesto
                        // (el cliente `cargo` real, la precedencia de los
                        // miembros y el 409 cuando discrepan).
                        "--test hsp363_cargo_group_cli",
                        // HSP-364: el repositorio clasico de Helm con el cliente
                        // `helm` real (indice derivado, .prov y digest).
                        "--test hsp364_helm_client",
                        // HSP-365: el proxy clasico de Helm verificado (el
                        // `helm` real resuelve contra el upstream y otra vez
                        // desde la cache).
                        "--test hsp365_helm_proxy",
                        // HSP-374: el grupo clasico de Helm (el `helm` real
                        // lee el indice compuesto de un miembro hosted y otro
                        // proxy, y el grupo nunca publica).
                        "--test hsp374_helm_group",
                        // HSP-367: el proxy de collections de Galaxy (la
                        // redireccion firmada se sigue aqui y nunca se le
                        // entrega al cliente).
                        "--test hsp367_galaxy_proxy",
                        // HSP-368: el proxy de modelos de Hugging Face (el
                        // cliente `hf` real descarga y el proxy cachea).
                        "--test hsp368_hf_proxy",
                        // HSP-369: el hosted de modelos de Hugging Face (el
                        // cliente `hf` real publica con `hf upload` y baja
                        // por commit; y las negativas de la credencial, la
                        // autorizacion, la cuota y la publicacion que se
                        // queda a medias).
                        "--test hsp369_hf_hosted_client",
                        "--test hsp297_format_prefixes",
                        "--test hsp297_trusted_listings",
                        "--test hsp304_format_access",
                        "--test hsp237_readiness",
                        "--test iam_policy_timestamps",
                        "--test hsp88_investigation_query",
                        "--test hsp89_investigation_freshness",
                        "--test hsp134_risk_facts_e2e",
                        "--test hsp137_ciclo_cve_e2e",
                    ).joinToString(" ") + " -- --test-threads=1",
                            skipStatusFile = "$uatRunRoot/dgraph-it-status.txt",
                        )
                    )
                // El arranque con S3 inalcanzable y el GC fenced: el barrido
                // coordinado borra con If-Match, y LocalStack no implementa el
                // DELETE condicional (501), asi que la suite levanta RustFS fijado
                // por digest (HSP138_S3_CONTAINER pone el nombre del contenedor).
                    sh(
                        measureCmd(
                            "integration (dgraph):s3-fenced-gc",
                            "execution",
                            "cargo test --workspace --test hsp138_s3_arranque_e2e -- --test-threads=1",
                            skipStatusFile = "$uatRunRoot/dgraph-it-status.txt",
                        )
                    )
                // HSP-314 F4 S2b (lote A): el binario real sobre el perfil de grafo con
                // los clientes de cada formato. Varios comandos para acotar el tiempo
                // de cada uno (un namespace por despliegue: 1-3 s de alta).
                // Maven, npm, PyPI, trust, proxy y migracion.
                    sh(
                        measureCmd(
                            "integration (dgraph):formats-a",
                            "execution",
                            "cargo test --workspace " + listOf(
                        "--test hsp105_trust_e2e",
                        "--test hsp106_proxy_e2e",
                        "--test hsp109_maven_cli",
                        "--test hsp109_maven_e2e",
                        "--test hsp110_maven_cli",
                        "--test hsp110_maven_remote_e2e",
                        "--test hsp111_npm_cli",
                        // HSP-372: el consumidor real del subregistro MCP (node + npm
                        // contra el binario real y Dgraph real).
                        "--test hsp372_mcp_consumer_it",
                        // HSP-380: el espejo del registro oficial de MCP contra el
                        // binario real y Dgraph real (la idempotencia sobre el grafo
                        // es lo que el catalogo en memoria no puede ver).
                        "--test hsp380_mcp_mirror_it",
                        // HSP-387: la marcha de paginas y la lectura exacta por la
                        // clave canonica sobre Dgraph real; el corpus mayor que el
                        // tope se corre aparte con --ignored (la carga no va en el
                        // gate focalizado).
                        "--test hsp387_mcp_pagination_it",
                        // HSP-381: el recorrido reproducible del stack aprobado (mise
                        // instala la herramienta, apm instala la skill y el consumidor
                        // MCP obtiene el descriptor y el artefacto; el paseo se repite
                        // con la cache del cliente vacia y la red externa cerrada, y la
                        // revocacion se mide).
                        "--test hsp381_approved_stack_it",
                        "--test hsp112_pypi_e2e",
                        "--test hsp143_npm_namespaces_cli",
                        "--test hsp123_migration_e2e",
                        "--test hsp135_vigencia_e2e",
                    ).joinToString(" ") + " -- --test-threads=1",
                            skipStatusFile = "$uatRunRoot/dgraph-it-status.txt",
                        )
                    )
                // Cargo, NuGet, Go, Helm, apt, yum, Terraform, Conan y Galaxy. Los
                // clientes reales (dotnet, podman, helm, go, conan via CONAN_BIN,
                // ansible-galaxy 2.19 via GALAXY_BIN) no se saltan: la suite hace
                // assert de que existen y falla si faltan.
                    sh(
                        measureCmd(
                            "integration (dgraph):formats-b",
                            "execution",
                            "cargo test --workspace " + listOf(
                        "--test hsp119_cargo_cli",
                        "--test hsp119_cargo_e2e",
                        "--test hsp156_cargo_proxy_cli",
                        "--test hsp156_cargo_proxy_e2e",
                        "--test hsp120_dotnet_client",
                        "--test hsp120_nuget_e2e",
                        "--test hsp231_nuget_group",
                        "--test hsp121_go_client",
                        "--test hsp121_helm_oci",
                        "--test hsp122_apt_client",
                        "--test hsp122_apt_e2e",
                        "--test hsp122_yum_client",
                        "--test hsp122_yum_e2e",
                        "--test hsp158_terraform_modules_client",
                        "--test hsp159_conan_client",
                        // HSP-375: el grupo de Conan 2 (el cliente `conan` real
                        // resuelve una receta propia y una externa por un solo
                        // remote, y cada revision viene del miembro que la
                        // posee).
                        "--test hsp375_conan_group",
                        // HSP-376: el grupo de collections de Ansible Galaxy (el
                        // cliente `ansible-galaxy` real instala una collection
                        // propia y su dependencia por un solo servidor, y cada
                        // version viene del miembro que la posee).
                        "--test hsp376_galaxy_group",
                        "--test hsp217_galaxy_client",
                        "--test hsp232_go_group",
                        "--test hsp235_rpm_proxy",
                        "--test hsp236_rpm_group",
                        "--test hsp300_go_sumdb",
                    ).joinToString(" ") + " -- --test-threads=1",
                            skipStatusFile = "$uatRunRoot/dgraph-it-status.txt",
                        )
                    )
                // HSP-314 F4 S2b: la direccion publica del despliegue (HSP-238) y el
                // mirror de Terraform con URLs de zip firmadas (HSP-157, HSP-304,
                // HSP-313), sobre el perfil de grafo: `bootstrap_graph_profile` cablea
                // `public_url` y `signing` con la misma funcion que el perfil embebido.
                    sh(
                        measureCmd(
                            "integration (dgraph):public-url-and-terraform",
                            "execution",
                            "cargo test --workspace " + listOf(
                        "--test hsp238_public_url",
                        "--test hsp157_terraform_mirror",
                        "--test hsp304_terraform_init",
                        "--test hsp313_signed_archive_url",
                    ).joinToString(" ") + " -- --test-threads=1",
                            skipStatusFile = "$uatRunRoot/dgraph-it-status.txt",
                        )
                    )
                // Registry lab, upstreams reales (red externa), OCI proxy/group, raw,
                // guias nativas, auditoria de formatos y el informe de conformidad
                // cruda (`raw_conformity_uat`).
                // A report is read only from the exclusive root of this run.
                    sh(
                        measureCmd(
                            "integration (dgraph):raw-and-external",
                            "execution",
                            "cargo test --workspace " + listOf(
                        "--test hsp223_registry_lab",
                        "--test hsp224_maven_central_real",
                        "--test hsp225_npm_registry_real",
                        "--test hsp226_pypi_registry_real",
                        "--test hsp227_raw_external",
                        "--test hsp228_oci_proxy",
                        "--test hsp229_oci_group",
                        "--test hsp230_oci_helm_public",
                        "--test hsp288_native_guides",
                        "--test hsp296_formats_audit",
                        "--test raw_conformity_uat",
                        "--test raw_hosted_restart_contract",
                    ).joinToString(" ") + " -- --test-threads=1",
                            skipStatusFile = "$uatRunRoot/dgraph-it-status.txt",
                        )
                    )
                // The report of this run is the one of the root of this run,
                // and it is newer than the start of the run: a report of
                // another run cannot pass this check.
                // UAT-EVIDENCE-FRESHNESS: the report that is checked is the
                // one of this run.
                sh(
                    "if [ ! -f \"\$HODEI_UAT_ROOT/raw-conformity.md\" ] || " +
                        "[ ! \"\$HODEI_UAT_ROOT/raw-conformity.md\" -nt \"\$HODEI_UAT_ROOT/started-at\" ]; then " +
                        "echo 'the conformity report is missing or is not from this run: the suite did not write it' >&2; " +
                        "exit 1; fi"
                )
                // A failed copy cannot remove the source evidence.
                sh(
                    "mkdir \"target/uat-archive/\$HODEI_UAT_RUN_ID/published\" && " +
                        "cp -f \"\$HODEI_UAT_ROOT/raw-conformity.md\" \"target/uat-archive/\$HODEI_UAT_RUN_ID/published/raw-conformity.md\""
                )
                sh("cat \"\$HODEI_UAT_ROOT/raw-conformity.md\"")
                archiveArtifacts(
                    artifacts = "$uatRunRoot/raw-conformity.md",
                    allowEmptyArchive = false,
                )
                // HSP-314 F4 S2c-B2: the OCI contract (pull and index), the doc-9
                // UAT, the resolution bundle, the capsule, the raw hosted contract,
                // the console and the capability matrix over the graph profile. A
                // Existing reports of other runs are not touched.
                    sh(
                        measureCmd(
                            "integration (dgraph):oci-and-doc9",
                            "execution",
                            "cargo test --workspace " + listOf(
                        "--test hsp118_bundle_contract",
                        "--test hsp126_capsule_oci",
                        // HSP-160: the trust passport of the capsule. Neither needs the
                        // graph. The external lane runs real `oras`, `cosign` and `gpg`;
                        // it REQUIRES those tools in PATH (it prints an explicit SKIP
                        // line when one is missing, so a run without them is visible).
                        "--test hsp160_trust_passport",
                        "--test hsp160_trust_passport_external",
                        "--test har04_raw_hosted_contract",
                        "--test hsp114_console_contract",
                        "--test hsp142_capability_matrix",
                        "--test blob_integrity_contract",
                        "--test doc9_uat",
                        "--test oci_pull_contract",
                        "--test oci_index_contract",
                        // HSP-314 P6: the OCI push contract, whose restart case
                        // crosses a kill -9 of the service with a durable session
                        // (HSP-201) and finishes the upload on the new process.
                        "--test oci_push_contract",
                    ).joinToString(" ") + " -- --test-threads=1",
                            skipStatusFile = "$uatRunRoot/dgraph-it-status.txt",
                        )
                    )
                // La UAT de doc-9 trae sus dieciseis escenarios, cada uno
                // con su comando y su resultado. La cuenta se comprueba
                // aqui y no en el test, porque el binario de pruebas no
                // garantiza el orden: un escenario que no se ejecute se
                // nota cuando el binario ha terminado.
                // Los tres informes de esta suite se comprueban en la raiz
                // de la corrida y con la marca de su inicio: un informe de
                // otra corrida no pasa la comprobacion.
                sh(
                    "for report in doc9.md oci-index-conformity.md oci-push-conformity.md; do " +
                        "if [ ! -f \"\$HODEI_UAT_ROOT/\$report\" ] || " +
                        "[ ! \"\$HODEI_UAT_ROOT/\$report\" -nt \"\$HODEI_UAT_ROOT/started-at\" ]; then " +
                        "echo \"the report \$report is missing or is not from this run: the suite did not write it\" >&2; " +
                        "exit 1; fi; done"
                )
                // Preserve copies only under this run's exclusive archive.
                sh(
                    "for report in doc9.md oci-index-conformity.md oci-push-conformity.md; do " +
                        "cp -f \"\$HODEI_UAT_ROOT/\$report\" \"target/uat-archive/\$HODEI_UAT_RUN_ID/published/\$report\" || exit 1; done"
                )
                // La cuenta de escenarios: el informe tiene que traer
                // los dieciseis, cada uno una vez. La comprobacion
                // vive en un script porque el DSL de la pipeline no
                // admite variables de shell en los literales, y una
                // comprobacion con variables es lo que hace falta.
                sh("bash scripts/check-doc9-uat.sh \"\$HODEI_UAT_ROOT/doc9.md\"")
                // Y el del indice, las etiquetas y los referrers, que es
                // **otro** informe otra vez: el del push certify el
                // push, y un caso de referrers en el no dice nada de lo
                // que el gate cree.
                sh("cat \"\$HODEI_UAT_ROOT/oci-index-conformity.md\"")
                archiveArtifacts(
                    artifacts = "$uatRunRoot/oci-index-conformity.md",
                    allowEmptyArchive = false,
                )
                // El informe del push OCI es la evidencia de la otra
                // mitad de la distribucion, y es **otro** informe: el de
                // la superficie cruda lo leen los gates de la
                // conformidad RAW, y un caso de OCI en el no dice nada
                // de lo que el gate cree.
                // Y el del push OCI, que dice que el protocolo se habla
                // con un cliente de verdad.
                sh("cat \"\$HODEI_UAT_ROOT/oci-push-conformity.md\"")
                archiveArtifacts(
                    artifacts = "$uatRunRoot/oci-push-conformity.md",
                    allowEmptyArchive = false,
                )
                // Y el de la UAT de doc-9, que es la evidencia de la
                // puerta del hito: dieciseis escenarios, cada uno con su
                // comando y su resultado, y la lista de lo que no se ha
                // podido certificar.
                sh("cat \"\$HODEI_UAT_ROOT/doc9.md\"")
                archiveArtifacts(
                    artifacts = "$uatRunRoot/doc9.md",
                    allowEmptyArchive = false,
                )
                }
            }
            }
        }

        stage("infrastructure (boot and processes)") {
            withEnv(uatEnv) {
            timestamps {
                // Exclusive hardware/container resources: Podman, RustFS, Dgraph,
                // host ports, and shared target/uat artifacts stay strictly serialized.
                lock(
                    resource = "podman-and-dgraph",
                    reason = "exclusive Podman/RustFS/Dgraph containers, ports, and target/uat artifacts",
                ) {
                    // UAT-EVIDENCE-ARCHIVE: every run remains at its own root;
                    // another root may still have a live writer.
                    sh("test -d \"\$HODEI_UAT_ROOT\"")
                    sh(
                        measureCmd(
                            "infrastructure:boot-and-containers",
                            "execution",
                            "cargo test --workspace " + listOf(
                        "--test binary_contract",
                        "--test distribution_contract",
                        "--test startup_errors",
                        "--test hsp116_localstack_fidelity",
                        "--test hsp116_s3_contract",
                        "--test hsp116_s3_bench",
                        "--test hsp139_localstack_conformance",
                        "--test hsp139_rustfs_conformance",
                        // HSP-402: la matriz de capacidades S3 declarada.
                        // El doble en proceso que ignora precondiciones no
                        // necesita contenedor; la mitad observada contra
                        // LocalStack comparte el banco de esta etapa.
                        "--test hsp402_s3_capabilities",
                        // HSP-406: el resume frio del multipart en S3, contra
                        // los bancos de esta etapa con su lane propia
                        // (HSP116_S3_CONTAINER / HSP139_S3_CONTAINER).
                        "--test hsp406_resume_stream",
                        // HSP-412: la estrategia de escritura (PUT pequeno,
                        // multipart directo, staging seguro) y sus carreras,
                        // contra los bancos de esta etapa con su lane propia
                        // (HSP116_S3_CONTAINER / HSP139_S3_CONTAINER nombran
                        // los contenedores de esta suite en su run).
                        "--test hsp412_write_strategy",
                        // HSP-414: la ruta de escritura con unico propietario
                        // del hash y barrera reducida a la mutacion de la
                        // clave CAS, contra los bancos de esta etapa con su
                        // lane propia (HSP116_S3_CONTAINER / HSP139_S3_CONTAINER
                        // nombran los contenedores de esta suite en su run).
                        "--test hsp414_write_route",
                        // HSP-417: el consumo del manifiesto de integridad
                        // por fragmentos en el object store (sidecars en el
                        // mismo cubo, sello y rango verificado, coherencia
                        // con el colector), contra los bancos de esta etapa
                        // con su lane propia (HSP116_S3_CONTAINER /
                        // HSP139_S3_CONTAINER nombran los contenedores de
                        // esta suite en su run).
                        "--test hsp417_sidecar_manifest",
                        // El recorrido del perfil de grafo (HSP-237, HSP-292):
                        // con HSP237_PROFILE_E2E=1 levanta con podman un
                        // Dgraph real y un S3, arranca el binario en perfil
                        // de grafo y mide la readiness al pararlos; sin la
                        // variable se salta (exit 0; el script lo reporta
                        // como NOT_RUN, exit 77).
                        "--test hsp237_profile_external_e2e",
                        // HSP-144 AC1/AC2/AC4: el backup/restore de las dos
                        // autoridades (Dgraph + cubo S3) automatizado: con
                        // HSP144_BACKUP_E2E=1 provisiona con podman DOS
                        // clusters Dgraph (el origen y el restaurado) y un
                        // LocalStack, publica por la superficie real,
                        // respalda con escritura concurrente (RPO/RTO
                        // medidos), destruye, restaura a recursos limpios,
                        // coteja los cinco campos del objeto CAS y prueba
                        // el restore parcial por prefijo con reinicio; sin
                        // la variable se salta (exit 0), y un salto se
                        // declara SKIPPED, nunca PASS.
                        "--test hsp144_backup_restore_s3_dgraph_it",
                        // Imagen OCI reproducible, perfiles declarativos y
                        // smoke de despliegue real con Podman (HSP-242).
                        "--test hsp242_oci_image",
                        // El camino comunitario (HSP-241) sobre el perfil de
                        // grafo: el tarball real contra un Dgraph y
                        // un S3 propios levantados con podman (sin podman el
                        // script sale 77 y la prueba lo dice: NOT_RUN visible).
                        // Con la documentacion que lee HSP-243, que no
                        // necesita Dgraph.
                        "--test hsp241_community_quickstart",
                        "--test hsp243_user_guides",
                        // Release verificable: SBOM SPDX/CycloneDX, provenance,
                        // matriz de licencias y firma OpenPGP (HSP-244).
                        "--test hsp244_verifiable_release",
                        // El SBOM de la imagen construida no lista surrealdb ni
                        // rocksdb (HSP-310); sin podman/syft: NOT_RUN visible.
                        "--test hsp310_image_sbom",
                        // Instalador y bundle de release verificable
                        // (HSP-259, HSP-263): scripts contra tarballs reales.
                        "--test hsp259_installer",
                        "--test hsp263_release_bundle",
                        // Politica de licencias, ausencia de surrealdb,
                        // arbol limpio y coherencia ARCH/target (HSP-289).
                        "--test hsp289_release_policy",
                        // Prueba contra Dgraph real (HSP-181): sin
                        // HODEI_GRAPH_IT_ENDPOINT la suite se salta a si
                        // misma (exit 0); con la variable corre los tres
                        // escenarios contra el Zero+Alpha con ACL y TLS.
                        "--test dgraph_it",
                        // Prueba de identidad HRN y esquema versionado
                        // (HSP-183): sin HODEI_GRAPH_IT_ENDPOINT se salta
                        // a si misma (exit 0); con la variable corre la
                        // convergencia de upserts concurrentes, el arranque
                        // idempotente y los rechazos de esquema
                        // incompatible contra el mismo Zero+Alpha.
                        "--test hsp183_identity_it",
                        // Prueba de guardas transaccionales (HSP-184):
                        // sin HODEI_GRAPH_IT_ENDPOINT se salta a si
                        // misma (exit 0); con la variable corre la
                        // carrera de dos clientes por la misma revision
                        // de tag, la serializacion de diez escritores
                        // por la guarda comun del ambito, la
                        // convergencia de identidad y la repeticion sin
                        // duplicar efecto tras un ACK perdido.
                        "--test hsp184_guards_it",
                        // Prueba del ledger de evidencia secuenciado
                        // (HSP-185): sin HODEI_GRAPH_IT_ENDPOINT se salta
                        // a si misma (exit 0); con la variable reproduce
                        // el contrato del ledger sobre el grafo
                        // (durabilidad tras cerrar el escritor, chequeo
                        // optimista de version, reentrega una sola vez,
                        // cursor sin saltos ni repeticiones, conflicto
                        // entre dos clientes) y la carrera de dos
                        // clientes con ACK perdido contra el mismo
                        // Zero+Alpha.
                        "--test hsp185_ledger_it",
                        // Prueba de IAM sobre Dgraph (HSP-186): sin
                        // HODEI_GRAPH_IT_ENDPOINT se salta; con el perfil
                        // real valida persistencia y aislamiento tras reconexion.
                        "--test hsp186_dgraph_iam_it",
                        // Prueba del EvidenceStore Dgraph (HSP-188): sin
                        // HODEI_GRAPH_IT_ENDPOINT se salta; con el perfil
                        // real valida recibos, identidad, scope e integridad CAS.
                        "--test hsp188_dgraph_evidence_it",
                        // Sesiones OCI reanudables de punta a punta (HSP-201),
                        // sin Dgraph.
                        "--test hsp201_oci_sessions_e2e",
                    ).joinToString(" "),
                        )
                    )
                // Prueba del libro coordinado de GC (HSP-192): sin
                // HODEI_GRAPH_IT_ENDPOINT se salta; con el perfil real
                // ejercita el claim CAS durable, el zombie con lease
                // vencido, las guardas de referencia en la misma
                // transaccion y el censo paginado por membresia contra
                // el mismo Zero+Alpha. Va en comando aparte porque las
                // claves de GC comparten el alpha con otras slices y
                // necesita un solo hilo.
                    sh(
                        measureCmd(
                            "infrastructure:hsp192_gc_ledger_dgraph_it",
                            "execution",
                            "cargo test --workspace --test hsp192_gc_ledger_dgraph_it -- --test-threads=1",
                            skipStatusFile = "$uatRunRoot/dgraph-it-status.txt",
                        )
                    )
                // Dos nodos reales sobre un mismo Dgraph (HSP-331): sin
                // HODEI_GRAPH_IT_ENDPOINT se salta; con el alpha real dos
                // aplicaciones independientes barren con el GC coordinado:
                // lease vigente => 409, expirada => generacion superior, el
                // zombie no borra y una particion falla cerrada. Un solo
                // hilo: comparten alpha y directorio de contenido.
                    sh(
                        measureCmd(
                            "infrastructure:hsp331_gc_two_nodes_dgraph_it",
                            "execution",
                            "cargo test --workspace --test hsp331_gc_two_nodes_dgraph_it -- --test-threads=1",
                            skipStatusFile = "$uatRunRoot/dgraph-it-status.txt",
                        )
                    )
                // El perfil HA minimo (HSP-145 AC1/AC4): DOS procesos reales
                // del binario detras de un balanceador minimo (round-robin
                // TCP) sobre la misma autoridad Dgraph y el mismo CAS. Sin
                // HODEI_GRAPH_IT_ENDPOINT se salta (y con HODEI_REQUIRE_IT=1
                // FALLA: higiene HSP-332); con el alpha real publica por
                // ambos caminos, mata un nodo con SIGKILL a mitad de commit
                // y mide RPO/RTO como JSON en target/uat/hsp145/. Un solo
                // hilo: comparten autoridad y directorio de contenido.
                    sh(
                        measureCmd(
                            "infrastructure:hsp145_ha_failover_dgraph_it",
                            "execution",
                            "cargo test --workspace --test hsp145_ha_failover_dgraph_it -- --test-threads=1",
                            skipStatusFile = "$uatRunRoot/dgraph-it-status.txt",
                        )
                    )
                // El humo del perfil productivo sobre la autoridad unica
                // (HSP-209): sin HODEI_GRAPH_IT_ENDPOINT se salta; con el
                // alpha real arranca el binario con RUN_MODE=dgraph
                // contra el mismo Zero+Alpha y el object store de la
                // serie HSP-116, y fija que Raw, OCI y confianza sirven
                // juntos sobre la autoridad unica, que el arranque no
                // toca un almacen local y que el fallback rechazado muere
                // nombrandolo. La evidencia queda en target/uat/hsp209/.
                // Un solo hilo: las claves propias se leen por membresia
                // sobre el alpha compartido.
                    sh(
                        measureCmd(
                            "infrastructure:hsp209_profile_smoke_it",
                            "execution",
                            "cargo test --workspace --test hsp209_profile_smoke_it -- --test-threads=1",
                            skipStatusFile = "$uatRunRoot/dgraph-it-status.txt",
                        )
                    )
                // El laboratorio de rendimiento del perfil de grafo (HSP-319 S1):
                // publica, lee y busca a escala pequena contra el alpha real y
                // falla si una peticion falla. Sin HODEI_GRAPH_IT_ENDPOINT se salta.
                // La comparacion con el baseline (docs/perf/baseline-graph.json) es
                // manual y de la misma maquina: ver docs/perf-lab.md.
                    sh(
                        measureCmd(
                            "infrastructure:hsp319_perf_lab_it",
                            "execution",
                            "cargo test --workspace --test hsp319_perf_lab_it -- --scales 200",
                            skipStatusFile = "$uatRunRoot/dgraph-it-status.txt",
                        )
                    )
                // El cierre productivo (HSP-213, HSP-314 F4): la promesa de que
                // el arbol del binario no enlaza ni surrealdb ni rocksdb se
                // comprueba contra el propio arbol de dependencias.
                    sh(measureCmd("infrastructure:production-closure", "setup", "bash scripts/check-production-closure.sh"))
                // HSP-536: la cadena de publicación completa contra un
                // `registry:2` en loopback (pull de la imagen, contenedor
                // y puerto efímero): imagen por su digest firmado,
                // attestations SPDX/CycloneDX/provenance y verificación
                // del registro contra el manifest firmado, con sus
                // negativos. Va aquí porque comparte el lock exclusivo
                // de Podman de esta etapa; nunca contacta GHCR.
                    sh(
                        measureCmd(
                            "infrastructure:publish-chain",
                            "execution",
                            "bash scripts/test-publish-release.sh",
                        )
                    )
                // HSP-537: la publicacion OCI del chart contra un
                // `registry:2` en loopback (contenedor y puerto
                // efimeros, mismo lock de Podman de esta etapa):
                // version derivada de appVersion sin tocar Chart.yaml,
                // push, pull por digest con bytes identicos, render
                // equivalente y ensayo de instalacion sin checkout,
                // con sus negativos de inmutabilidad y fail-closed.
                // Nunca contacta GHCR.
                    sh(
                        measureCmd(
                            "infrastructure:chart-publish",
                            "execution",
                            "bash scripts/test-publish-chart.sh",
                        )
                    )
                // La mitad observable del retiro, con el proceso real: el
                // binario rechaza el perfil embebido con el mensaje de
                // migracion (nombra la retirada y el perfil [graph]) y no crea
                // el almacen local. En el mismo arbol corre el ensayo de
                // rollback (HSP-213/AC3): volver atras no levanta dos
                // autoridades.
                    sh(
                        measureCmd(
                            "infrastructure:hsp213_profile_and_rollback",
                            "execution",
                            "cargo test -p hodei-artifacts-api --test hsp213_profile_rejection --test hsp213_rollback_single_authority",
                        )
                    )
                }
            }
            }
        }

        stage("e2e (real clients and conformance)") {
            // The evidence of this stage is written in the root of this run
            // and read from it: the producers and the consumers of a run
            // agree, and two runs do not write over each other.
            withEnv(uatEnv) {
            timestamps {
                // Exclusive Podman image store, fuse-overlayfs, and host ports stay serialized.
                lock(
                    resource = "podman-runtime",
                    reason = "exclusive Podman image store, fuse-overlayfs, and host ports",
                ) {
                    // The preflight is measured like every other gate: a
                    // missing tool fails this phase and archives the final
                    // verdict in this run root before the pipeline stops
                    // (HSP-505), instead of dying outside any measurer.
                    sh(measureCmd("e2e:oci-preflight", "setup", "bash scripts/oci-e2e-preflight.sh"))
                    sh(measureCmd("e2e:oci-conformance-build", "compile", "bash scripts/oci-conformance.sh"))
                    // The suite writes only under this run's evidence root.
                    // The measured shell returns the suite's own exit code,
                    // captured before the status file is written and never
                    // the echo's, shows the log, and runs the delivery
                    // checks inside the same measured process: a failing
                    // suite or a missing/stale compatibility report is
                    // recorded FAILED and finalized by the measurer in
                    // this run root (HSP-505). The status file is kept as
                    // evidence of the suite's real exit code. The report
                    // checked is this run's: newer than the run start, so
                    // a report of another run cannot pass the check.
                    sh(
                        "env CARGO_TARGET_DIR='$pipelineCargoDir' python3 scripts/test-cost-history.py measure --out-dir $pipelineReportsDir " +
                            "--stage 'e2e (real clients and conformance)' --phase execution " +
                            "--shell 'cargo test --workspace --test oci_e2e_contract -- --test-threads=1 --show-output " +
                            "> \"\$HODEI_UAT_ROOT/oci-e2e.log\" 2>&1; code=\$?; " +
                            "printf \"%s\\n\" \"\$code\" > \"\$HODEI_UAT_ROOT/oci-e2e.status\"; " +
                            "cat \"\$HODEI_UAT_ROOT/oci-e2e.log\"; " +
                            "if [ \"\$code\" -ne 0 ]; then echo \"the OCI E2E suite did not pass: the log is the oci-e2e.log of this run\" >&2; exit \"\$code\"; fi; " +
                            "if [ ! -f \"\$HODEI_UAT_ROOT/oci-compatibility.md\" ] || [ ! \"\$HODEI_UAT_ROOT/oci-compatibility.md\" -nt \"\$HODEI_UAT_ROOT/started-at\" ]; then " +
                            "echo \"the OCI compatibility report is missing or is not from this run: the suite did not write it\" >&2; exit 1; fi; " +
                            "bash scripts/check-oci-compatibility.sh \"\$HODEI_UAT_ROOT/oci-compatibility.md\"; check_code=\$?; exit \"\$check_code\"'"
                    )
                    sh("cat \"\$HODEI_UAT_ROOT/oci-compatibility.md\" || true")
                    archiveArtifacts(
                        artifacts = "$uatRunRoot/oci-e2e.log",
                        allowEmptyArchive = true,
                    )
                    archiveArtifacts(
                        artifacts = "$uatRunRoot/oci-compatibility.md",
                        allowEmptyArchive = true,
                    )
                    archiveArtifacts(
                        artifacts = "$uatRunRoot/oci-conformance",
                        allowEmptyArchive = true,
                    )
                }
            }
            }
        }

        stage("frontend (components)") {
            timestamps {
                // The gate requires Bubblewrap's tmp-overlay and bind-fd support.
                // Its failure is recorded as NOT_RUN, never as a successful gate.
                // npm and browser caches live only for the sandbox lifetime.
                sh("python3 scripts/test-cost-history.py frontend-sandbox --out-dir $pipelineReportsDir")
            }
        }
        }

        stage("report (test cost history)") {
            timestamps {
                // Duration is the wall time since the start stamp and status
                // is `auto`. Per-phase compile/execution and NOT_RUN metrics
                // are merged from `.pipeline-phases.jsonl` when present, and
                // the unified delivery verdict refuses accreditation if any
                // mandatory guarantee ended as NOT_RUN, BLOCKED or FAILED.
                sh(
                    "python3 scripts/test-cost-history.py record " +
                        "--source-type pipeline " +
                        "--stage pipeline " +
                        "--phase execution " +
                        "--status auto " +
                        "--started-at-file $pipelineReportsDir/.pipeline-start.json " +
                        "--phases-file $pipelineReportsDir/.pipeline-phases.jsonl " +
                        "--suite 'pipeline:$pipelineMode' " +
                        "$costComparabilityFlags " +
                        "--out-dir $pipelineReportsDir " +
                        "--verdict-out $pipelineReportsDir/delivery-verdict.json " +
                        "--render"
                )
                archiveArtifacts(
                    artifacts = "$pipelineReportsDir/index.html",
                    allowEmptyArchive = false,
                )
                // The verdict and the per-phase log travel with the report.
                // Both tolerate absence (allowEmptyArchive = true, the same
                // defensive criterion as the e2e evidence above): this stage
                // must not break because a run died before writing them.
                archiveArtifacts(
                    artifacts = "$pipelineReportsDir/delivery-verdict.json",
                    allowEmptyArchive = true,
                )
                archiveArtifacts(
                    artifacts = "$pipelineReportsDir/.pipeline-phases.jsonl",
                    allowEmptyArchive = true,
                )
                sh(
                    "python3 scripts/test-cost-history.py enforce-verdict " +
                        "--out-dir $pipelineReportsDir " +
                        "--input $pipelineReportsDir/delivery-verdict.json"
                )
            }
        }
    }
}
