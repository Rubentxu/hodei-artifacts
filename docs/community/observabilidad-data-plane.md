# Observabilidad y diagnóstico del data plane — contadores medidos, etiquetas acotadas

> HSP-415 (LST-12). La fuente de verdad ejecutable de este contrato es
> `hodei_hub_s3::observability` (`crates/hodei-hub-s3/src/observability.rs`), la
> ruta de lectura contada en `crates/hodei-hub-s3/src/store.rs`
> (`ReadRouteCounters`) y el pulso del presupuesto `BudgetPulse`
> (`src/upload_budget.rs`). Los contadores de escritura, gate y rango que aquí
> se agregan fueron clavados por sus propios testigos: HSP-403 (presupuesto
> conjunto del data plane), HSP-412 (estrategia de escritura), HSP-414
> (propietario único del hash y barrera reducida) y HSP-417 (manifiesto de
> integridad por fragmentos).

## Qué es y qué no es

Este contrato **agrega** en un snapshot legible y etiquetado los contadores
de escritura, gate, rango y presupuesto que ya existían — sin cambiar la
semántica de ninguno — y **instrumenta** la única ruta que nadie contaba: la
de lectura (GET, HEAD, Range, bytes útiles servidos y fallos de integridad
observables, AC#1), con el mismo estilo de contador en proceso que clavó
HSP-414 y sin otra API administrativa ni almacén de telemetría. Tampoco es
un daemon, ni Prometheus, ni un panel, ni autotuning, ni un *benchmark*, ni
un segundo doctor: el consumo de este diagnóstico corresponde al Deployment
Doctor **DST2-14**, que todavía no existe en el repositorio. El snapshot es
consumible sin acoplarse a él.

## La regla del contrato: ningún consejo declara rendimiento real desde un contador teórico

El diagnóstico distingue dos naturalezas y las rotula siempre:

- **Medido** (`measured`): el valor de un contador en el instante del
  snapshot. Los contadores son **hechos acumulados del proceso**, no una
  serie temporal ni una certificación de rendimiento.
- **Declarado** (`declared`): la configuración que acota lo medido — los
  límites de la ruta de escritura, el perfil del backend y su matriz de
  capacidades, el techo por réplica y por despliegue del presupuesto. La
  procedencia es evidencia de **límites**, nunca de rendimiento.

Lo que nadie midió se muestra como **unknown** (o como *no medido*), jamás
disfrazado de cero. Y la cardinalidad de las etiquetas está **acotada por
construcción**: el vocabulario es un conjunto cerrado de palabras estáticas.
Un *digest*, una URL, una cuenta o un secreto no tiene palabra en él y no
puede entrar; un test lo demuestra con valores adversarios.

## Dónde viven los contadores

| Contador | Fuente | Tarea |
| --- | --- | --- |
| `WriteRouteCounters` / `WriteRouteSnapshot` (PUT, create, part, part-copy, complete, copy, abort, `hashers_started`, `gate_lock_waits`, `gate_lock_wait_nanos`) | `crates/hodei-hub-s3/src/store.rs` | HSP-412 / HSP-414 |
| `ReadRouteCounters` / `ReadRouteSnapshot` (`gets`, `range_gets`, `heads`, `bytes_served`, `integrity_failures`) — los GET, HEAD y Range GET de lectura contados en el intento y los veredictos de integridad de la ruta de lectura; `bytes_served` cuenta los bytes leídos: en la ruta bufferizada al recolectar el cuerpo (ANTES del veredicto de integridad — una GET corrupta los reporta aunque el llamador no reciba ninguno) y en la sesión, cada chunk servido | `crates/hodei-hub-s3/src/store.rs` | HSP-415 (AC#1) |
| `WriteRouteLimits` (umbral *small*, `part_size`, partes en vuelo, memoria por sesión) | `crates/hodei-hub-s3/src/store.rs` | HSP-412 |
| `RangeIntegrityAccounting` / `RangeIntegritySnapshot` (`manifest_ranges_served`, `strict_fallbacks`, `blocks_read`, `source_bytes_read`, `bytes_served`) | `crates/hodei-hub/src/integrity_manifest.rs` | HSP-417 |
| `DataPlaneLimits` / `BudgetProfile` (perfil, clases, réplicas, *pool* por réplica, techo de despliegue) | `src/upload_budget.rs` | HSP-403 |
| Disponibilidad medida del *pool* y de las clases (permisos libres de los semáforos) | `src/upload_budget.rs` | HSP-403 / HSP-415 |

La matriz de capacidades declarada por familia de backend vive en
`hodei_hub_s3::capabilities`; sus estados y su alcance están descritos en el
[contrato S3](contrato-s3.md).

## El diagnóstico del data plane

`WriteRouteDiagnostic` es el snapshot del coste real del data plane:
escritura, lectura (GET/HEAD/Range con sus bytes) y rangos verificados. Se
construye de dos maneras:

- `WriteRouteDiagnostic::of_store(&store, rango_opcional)` — sobre una tienda
  viva, cuyos contadores de ambas rutas comparten todas las sesiones que
  abrió.
- `WriteRouteDiagnostic::of(snapshot_escritura, snapshot_lectura, límites,
  capacidades, rango_opcional)` — desde las piezas, cuando el que compone ya
  las sostiene.

El snapshot del accounting de rango (HSP-417) se **consume tal cual**: quien
sostiene el `RangeIntegrityAccounting` pasa su `the_snapshot()`; el
diagnóstico no toca esa semántica. Si nadie lo mide, el campo es `None` y el
informe dice *not measured*.

Los contadores de lectura se cuentan **en el intento** — un GET gastado es
una operación gastada, haya o no veredicto — y los bytes servidos se cuentan
**al entregarse**. Un fallo de integridad observable (un *digest* que no
cuadra, una longitud que miente) es un contador: la negativa nunca es
silenciosa.

El `Display` produce un informe breve (una lectura, no una serie):

```text
data plane diagnostic (write route, measured)
backend: rustfs, declared by HSP-139 (hsp139_rustfs_conformance) against rustfs/rustfs:latest, pinned digest 0dff1515
operations (measured): put_object=1 create_multipart=0 upload_part=0 upload_part_copy=0 complete_multipart=0 copy_object=0 abort_multipart=0 get=3 head=2 range_get=1
hashers started (measured): 1
gate (measured): 2 acquisitions, 100 ns total, average wait 50 ns
reads (measured): get=3 range_get=1 head=2 bytes_served=512 integrity_failures=0
range integrity (measured): not measured
limits (declared): small_object_threshold=1048576 part_size=8388608 max_inflight_parts=4 the_memory_per_session=33554432
backend not accredited (declared): conditional_delete=unsupported ...
advice: none (the measured counters are quiet)
```

## El vocabulario de etiquetas está cerrado

`THE_LABELS` (doce palabras): los siete tipos de operación que
`WriteRouteSnapshot` cuenta — `put_object`, `create_multipart`,
`upload_part`, `upload_part_copy`, `complete_multipart`, `copy_object`,
`abort_multipart` —, los tres de la ruta de lectura que `ReadRouteSnapshot`
cuenta — `get`, `head`, `range_get` — y los dos desenlaces que el
accounting de rango distingue — `manifest_range`, `strict_fallback`. Los
códigos de consejo (`THE_ADVICE_CODES`, cinco palabras) y las notas de
saturación del pulso (`THE_SATURATION_NOTES`, ocho palabras) están cerrados
igual. La procedencia del backend habla solo las palabras del vocabulario de
capacidades (`documented`, `observed`, `unsupported`, `unknown`), y los
campos medidos que un consejo puede citar son la lista cerrada
`THE_MEASURED_FIELDS`.

La cardinalidad es así **acotada por construcción**: ninguna etiqueta lleva
contenido. El test `no_high_cardinality_value_can_enter_the_diagnosis`
renderiza el diagnóstico con contadores adversarios (`u64::MAX`) y comprueba
que no aparece ninguna secuencia con forma de *digest*, URL, ARN, cuenta ni
secreto.

## Los consejos y su evidencia

Cada consejo es un aviso codificado, una frase accionable y **los campos
medidos que lo sustentan**. `THE_MEASURED_FIELDS` (la lista cerrada de
nombres de contadores medidos) es lo único que un consejo puede citar; los
límites declarados están fuera a propósito. Un test recorre una batería de
*snapshots* — de escritura y de lectura — y sostiene que todo consejo cita
solo campos medidos; otro sostiene que su texto no certifica rendimiento.

| Código | Hecho medido que lo dispara | Consejo | Evidencia citada |
| --- | --- | --- | --- |
| `gate_waited` | `gate_lock_wait_nanos > 0` | La barrera de publicación costó esperas: mantener pequeña la sección crítica y mirar quién más toma el *gate* antes de añadir concurrencia. | `gate_lock_waits`, `gate_lock_wait_nanos` |
| `writes_copied` | `copy_object + upload_part_copy > 0` | La ruta gastó operaciones de copia en el almacén (la ruta *staging* replica bytes por diseño): confirmar que este despliegue quiere esa copia extra. | `copy_object`, `upload_part_copy` |
| `routes_aborted` | `abort_multipart > 0` | Hubo rutas multipart que murieron antes o en el commit: si se agrupan, mirar las negativas y cancelaciones alrededor. | `abort_multipart` |
| `strict_fallback_majority` | En el accounting de rango: `strict_fallbacks > manifest_ranges_served` | La mayoría de los rangos medidos cayó a la ruta estricta: la evidencia del manifiesto faltó u obsolesció donde ocurrieron; revisar el ciclo de vida del *sidecar*. | `manifest_ranges_served`, `strict_fallbacks` |
| `integrity_failures_observed` | `integrity_failures > 0` | La ruta de lectura rechazó contenido cuyo *digest* o longitud mintió: esos bytes no se sirvieron más allá del veredicto; mirar la fuente que los guardó y quién los escribió. | `integrity_failures` |

Contadores en calma, diagnóstico sin consejos: la ausencia de consejo es la
respuesta honesta. La detección de **saturación** vive en el pulso del
presupuesto (abajo); la de **backend incompatible** en la procedencia
declarada (las operaciones que nada acredita, *unknown* incluido); la de
**posible doble replicación** en el aviso `writes_copied` (hecho medido de
operaciones gastadas, nunca una afirmación de rendimiento).

## El pulso del presupuesto

`UploadBudget::the_budget_pulse()` expone en un instante la **disponibilidad
medida** — permisos libres del *pool* conjunto, de los turnos de subida y de
cada clase (validación, sesiones multipart, bytes multipart, mantenimiento),
más el *spool* y el registro de veredictos — junto a los **límites
declarados** — perfil, *pool* por réplica, réplicas y techo de despliegue
(por réplica × réplicas, expuesto y nunca impuesto). Un despliegue que
declaró el *spool* ilimitado lo ve como ilimitado (`available_bytes: None`
con su `declared_limit_bytes: 0`), no como cero.

`BudgetPulse::the_saturation()` nombra la saturación **solo desde la
disponibilidad medida** con el vocabulario cerrado `THE_SATURATION_NOTES`
(`upload_slots`, `pool`, `validation_slots`, `multipart_sessions`,
`multipart_bytes`, `maintenance_transfers`, `maintenance_bytes`, `spool`):
una clase cuyo permiso medido llegó a cero se nombra; un límite declarado
jamás nombra una saturación por sí solo. Un presupuesto aislado (no conjunto)
declara lo que no acota: sin perfil, sin *spool*, con el *pool* que siempre
acotó.

## Consumo futuro: DST2-14

El consumo previsto es directo y sin acoplamiento: tanto
`WriteRouteDiagnostic` como `BudgetPulse` son *snapshots* copiables con un
`Display` breve; el doctor futuro los lee, los compone y los explica. No hay
almacén de telemetría, ni API administrativa nueva, ni segundo doctor: este
contrato es la **fuente de hechos**; el doctor será la **voz**. La
verificación compartida con DST2-14 queda documentada aquí.

## Límites declarados (lo que hoy NO se mide)

- **Bytes útiles de escritura**: la ruta de escritura no lleva contador de
  bytes; los bytes útiles medidos son los de la lectura (`bytes_served`) y
  los del accounting de rango (`source_bytes_read`, `bytes_served`).
- **Solo la tienda S3**: los contadores de lectura viven en el backend S3.
  El *file store* no los lleva, y los veredictos que la capa de sesiones del
  `hodei-hub` decide por encima de la tienda no incrementan este contador:
  aquí se cuenta la ruta de lectura de la tienda, que es donde el coste del
  *object store* se gasta.
- **Serie temporal**: los contadores son acumulados del proceso. Los
  percentiles no se obtienen de contadores acumulados ni de sumas y medias.
  Las tendencias requieren lecturas periódicas y un alcance comparable; este
  contrato no publica percentiles.
- **Rendimiento**: nada aquí certifica *throughput* ni latencia externa; los
  contadores son hechos, y los límites, declaraciones.

## La batería que sostiene el contrato

Los tres focales del AC#1 (contabilidad por transferencia y bytes útiles,
ocupación cero tras cancelación, fallo de integridad observable) están
sostenidos por tests deterministas, sin contenedores:

- `crates/hodei-hub-s3/tests/hsp415_data_plane_diagnostic.rs` — trece tests
  en proceso: el banco de *wire* (`tests/common/wire.rs`, HTTP/1.1 real en
  *loopback*) sirve un objeto de mentira para la contabilidad — un GET, un
  HEAD y un Range cuentan exactamente 1/1/1 y los bytes servidos cuadran —
  y para la integridad — la fuente corrupta y la que miente en la longitud
  se rechazan y el rechazo se ve en el contador, en el *snapshot*, en el
  informe y en el consejo; más la tienda sin red en calma, los hechos leídos
  tal cual los contadores los cuentan, el consejo citando solo evidencia
  medida, el vocabulario cerrado, la cardinalidad acotada y el *unknown*
  mostrado como tal.
- `tests/hsp415_budget_cancellation.rs` (crate raíz) — dos tests de la
  ocupación cero: la escritura cancelada devuelve slot y reserva al plano
  conjunto y el pulso lo muestra en calma; la sesión negada jamás perturbó
  el plano.
- `src/upload_budget.rs` (`hsp415_budget_pulse_tests`) — cinco tests del
  pulso: disponibilidad medida junto a límites declarados, movimiento con
  los permisos tomados, saturación solo desde lo medido, presupuesto
  aislado declarando lo que no acota, vocabulario cerrado.

Los dos targets están registrados en la suite *fast* de `pipeline.kts`.

## Pull administrativo local de snapshots

`GET /api/v1/metrics` publica JSON en el **listener de la API existente**.
No abre un puerto de métricas ni incorpora un exportador, un collector, un
broker de observabilidad o un cliente de Grafana. El producto sigue
requiriendo el perfil Graph para arrancar: «sin broker de observabilidad»
no significa «sin Dgraph».

La ruta está cerrada por defecto. Se abre con el opt-in existente
`HODEI_SECURITY__ADMIN_API_ENABLED=true`, pero sigue requiriendo un Bearer
JWT verificado y un permiso Cedar para
`Admin::Action::"AccessAdminApi"` sobre el recurso concreto
`Admin::AdminApi::"hrn:hodei:admin:global:<cuenta-verificada>:AdminApi/get-metrics"`.
La cuenta del HRN delimita el permiso administrativo, **no los datos**:
concederlo permite observar fuentes compartidas del proceso, incluidas las
operaciones de otras cuentas. No debe concederse como si fuera un permiso
de métricas de una cuenta. Un permiso para otra ruta no abre esta.

### Cobertura y forma del JSON

La proyección tiene campos cerrados: `scope`, `process_instance_id`,
`observation_epoch`, `epoch_semantics`, `counter_lifetime`, `consistency`,
`proxy`, `budget`, `s3` y `ledger`. No serializa `AppState`, su configuración ni objetos de
identidad. No devuelve cuentas, usuarios, digests, rutas de artefactos,
URLs, credenciales, correlaciones ni etiquetas de cardinalidad ilimitada.
Los nombres de backend son el vocabulario cerrado `proxy_plane` y
`upload_admission`; no son URIs de configuración.

- `scope: "process"`: son las fuentes retenidas por esta composición local,
  no una suma del clúster ni todos los handlers HTTP.
- `proxy.status: "configured"` incluye los doce contadores de
  `ProxyMetrics::snapshot()` de la instancia `ProxyPlane` retenida por
  `AppState`: `hits`, `misses`, `revalidated`, `refreshed`, `stale`,
  `negative_hits`, `offline_hits`, `offline_misses`, `quarantined`,
  `coalesced`, `upstream_requests` y `upstream_errors`. Un cero en una
  fuente configurada es una lectura real. Sin plano, el estado es
  `not_configured` y **no hay contadores**, en vez de ceros inventados.
- `budget` procede de `UploadBudget::the_budget_pulse()`. `measured`
  contiene disponibilidad del pool y de los slots de subida, el registro
  de veredictos y las lecturas opcionales de las clases conjuntas y del
  spool. `declared` contiene perfil, pool por réplica, réplicas, techo de
  despliegue y límite de spool. `deployment_ceiling_bytes` es un límite
  **declarado**, nunca consumo medido. El modo `isolated` no tiene clases
  conjuntas: sus lecturas son `not_configured`, no cero. En modo `joint`,
  cada lectura opcional disponible lleva `status: "measured"` y `value`;
  cada límite presente lleva `status: "declared"` y `value`. El spool
  declarado ilimitado conserva su límite declarado `0` y una disponibilidad
  `not_measured`: no existe un permiso finito que leer.
- `budget.admission_histograms` publica dos operaciones cerradas, `validation`
  y `maintenance`, desde el recorder compartido de ese mismo `UploadBudget`.
  Son latencias de **admisión exitosa** de permisos, no de validación,
  mantenimiento, transferencia, disco, red o backend completos. El detalle y
  los estados de pérdida se describen abajo.
- `s3.status: "configured"` publica los contadores que los wrappers del
  store S3 **ya publican** (`hodei_hub_s3::observability`), leídos a
  través de un puerto propio de la composición (`S3Observability`), que
  el bootstrap cablea en el único sitio donde el store S3 se abre. Son
  los cuatro grupos medidos del wrapper, sin métricas nuevas: `write_route`
  (`put_object`, `create_multipart`, `upload_part`, `upload_part_copy`,
  `complete_multipart`, `copy_object`, `abort_multipart`, `hashers_started`,
  `gate_lock_waits`, `gate_lock_wait_nanos`), `read_route` (`gets`,
  `range_gets`, `heads`, `bytes_served`, `integrity_failures`),
  `staging_cleanup` (`dropped`, `failed`) y `settlements`
  (`written_under_condition`, `written_verified`, `settled_deduplicated`,
  `settled_repaired`, `settled_unsettled`, `refused_precondition`,
  `refused_conflict`, `refused_lost_acks`). El vocabulario en el wire es
  el del wrapper: cada grupo lleva exactamente los campos de su snapshot
  y ningún nombre de cuenta, bucket, clave o digest puede entrar. Un cero
  en un store configurado es una lectura real. Cuando el contenido no
  vive en S3 (backend filesystem, o el puerto no compuesto), la sección
  dice `not_configured` y **no hay contadores**, en vez de ceros
  inventados.
- `ledger` dice `not_measured`: el ledger medido no está compuesto en
  esta ruta. Esta vía no lo presenta como conectado ni inventa ceros.

### Identidad de proceso, época y precisión de la observación

`process_instance_id` es un UUIDv4 opaco inicializado una sola vez, al atender
el primer snapshot autorizado de cada ejecución del proceso. Permanece igual
entre lecturas, clones y nuevas composiciones de `AppState` dentro de esa
ejecución; una nueva ejecución obtiene otra identidad. No se deriva del PID
ni de un reloj: no es una fecha de arranque, una identidad de dominio ni una
etiqueta métrica. Permite distinguir ejecuciones, no certificar un reinicio
del sistema operativo, durabilidad o resets de las fuentes retenidas.

El oráculo usa el endpoint del router con las fixtures en memoria y dos
composiciones independientes por proceso. Además ejecuta dos veces el mismo
binario de pruebas en procesos nuevos y contrasta sus identidades UUIDv4.
No abre un servidor ni reproduce el arranque completo del despliegue. El
probe no se ignora; cada hijo debe ejecutar un caso y devolver un único
resultado estructurado. La custodia y la señal de timeout por pidfd del test
padre se verifican en Linux; no se presenta esa prueba como portabilidad de
su control de procesos a otros sistemas.

`observation_epoch` es metadato opaco creado al construir `AppState`.
`epoch_semantics: "state_composition"` identifica esa composición y se
conserva al clonarla. Una nueva construcción obtiene otra época aunque
ocurra en el mismo proceso: **no acredita un reinicio del sistema
operativo**. Los builders configuran esa composición antes de servirla;
la época no es una etiqueta métrica ni un identificador de dominio.

`counter_lifetime: "retained_source_instance"` advierte que los contadores
pertenecen a las fuentes retenidas. Inyectar un `Arc<ProxyPlane>` que ya
existía no lo reinicia: otra composición puede tener una época nueva y
leer el mismo contador acumulado. La época no proporciona por sí sola
una línea base cero ni una señal de reset.

`consistency: "approximate_non_transactional"` describe la lectura: los
contadores atómicos y los semáforos se leen por separado, sin una
transacción conjunta. Cada histograma legible conserva count, sum y buckets
de las mismas muestras, pero no hay transacción entre operaciones, gauges
y fuentes. No hay p95/p99, latencias certificadas ni agregación entre réplicas.
Este pull no sustituye el diagnóstico `Display` existente ni la correlación
HTTP y de auditoría.

### Histogramas acotados de admisión exitosa

Los métodos públicos `UploadBudget::acquire_validation` y
`UploadBudget::acquire_maintenance` toman un `Instant` al comenzar su ejecución
y registran la duración únicamente cuando devuelven un permiso con éxito.
La espera en cola está incluida; el uso posterior del permiso no lo está.
Rechazos por tamaño, saturación, timeouts y futuros cancelados **no añaden
muestras**. Se conserva el orden de adquisición, la liberación de permisos y
el resultado de admisión. El fallback aislado `acquire` no se instrumenta de
nuevo: no hay doble conteo por recorrerlo.

El recorder vive en un `Arc` del propio presupuesto y se conserva al clonarlo.
El pulso y el endpoint leen esa misma instancia. Una nueva construcción de
presupuesto, incluida `with_payload_limit`, crea otra fuente; una recomposición
de `AppState` que retenga un clone no reinicia la anterior. La época de
composición y la identidad de proceso mantienen su significado, no pasan a
ser etiquetas del histograma ni garantías de reset.

Cada operación legible lleva `status: "measured"`, `count`, `sum_ns`,
`buckets` y `complete`. Los buckets son acumulativos e inclusivos. La constante
`ADMISSION_BUCKET_UPPER_BOUNDS_NS` es la autoridad de sus ocho límites finitos:
1 µs, 10 µs, 100 µs, 1 ms, 10 ms, 100 ms, 1 s y 10 s. Es una escala convencional
por décadas para diagnóstico, **no un SLO medido ni una promesa de rendimiento**.
El noveno bucket tiene `upper_bound_ns: null`, representación JSON explícita de
`+Inf`, y su `count` coincide con el count del histograma. Los otros límites se
expresan en nanosegundos enteros. No se serializa Infinity ni NaN.

La actualización usa `try_lock`, sin espera ni lock durante `await`, con un
número fijo de buckets. Si hay contención, poison o un valor que no cabe en la
aritmética de duración/count/sum/buckets, la admisión conserva su resultado.
Una muestra que no cabe se omite entera, sin wrap, clamp ni actualización
parcial. `complete: false` es una señal persistente de **al menos una muestra
omitida**; no cuantifica cuántas. Los valores conservados son entonces un
subconjunto, nunca prueba de que una carga nula o una distribución completa
hayan sido observadas. Si el recorder no puede leerse por contención o poison,
la operación lleva `status: "not_measured"`, sin contadores fabricados.

La memoria y la cardinalidad son fijas: dos operaciones y nueve buckets por
operación, sin cuentas, actores, URLs, digests o identificadores de ejecución.
`sum_ns/count` no proporciona percentiles. Tampoco estos histogramas acreditan
la latencia de transferencias o de todos los backends, durabilidad o una
campaña de rendimiento. Los enteros del JSON requieren consumidores que
preserven su precisión; el tipo TypeScript `number` generado no promete
precisión arbitraria para acumulados grandes.

El oráculo HTTP usa JWT/Cedar y el router existentes, adquiere permisos públicos
sobre clones del mismo presupuesto, fuerza `Pending` con permisos retenidos y
los libera explícitamente, sin sleeps ni servidor nuevo. El Snapshot posterior
ve un incremento por cada operación y otra composición observa el mismo
recorder. Los tests locales comprueban límites exactos y adyacentes, suma,
bucket infinito, contención, poison, límites numéricos, ramas conjuntas,
rechazos y cancelaciones sin cambiar las decisiones de admisión.

Las pruebas focales viven en `src/handlers/metrics.rs`: router productivo,
JWT y Cedar reales sobre puertos de almacenamiento en memoria, admisión y
liberación del presupuesto, y resolución real de una ausencia de proxy en
modo offline. Este último oráculo no conecta a un upstream ni prueba una
transferencia remota, durabilidad o integración completa de S3/Dgraph.
