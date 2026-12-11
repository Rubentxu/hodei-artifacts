# Asesor de tiering de solo lectura (HSP-326)

Recomienda, por digest, el tier en el que viviría un blob **citando los hechos que usó**, y no
ejecuta ninguna colocación. Mover bytes entre tiers es otra tarea con otra acción Cedar
(`ManageStorageRelocation`, ver `storage-migration.md`); este tramo solo aconseja.

| Operación | Ruta | Autorización |
| --- | --- | --- |
| Aconsejar | `GET /api/v1/storage/tiering/advice?repository=<clave>[&after=sha256:<hex>][&limit=<n>]` | acción Cedar dedicada `Artifacts::Action::"ExploreStorageTiering"` sobre el repositorio |

Ninguna otra acción la implica (ni `DownloadAsset`, ni `ManageStorageRepair`, `ManageStorageMigration`
o `ManageStorageRelocation`), y ella no concede ninguna de esas. Está declarada en
`config/community/schema.json` y `config/examples/schema.json`.

## Qué hechos existen realmente

Se comprobó contra el catálogo, el ledger y el almacén antes de diseñar. Nada se inventa.

| Hecho | Origen | Estado |
| --- | --- | --- |
| `size_bytes` | metadatos del almacén (`BlobStore::length`) | usado |
| `age_secs` (desde la última escritura o reutilización) | metadatos del almacén (`BlobStore::age`, nuevo, solo lectura) | usado si el almacén guarda fecha; el almacén de ficheros sí, S3 y los envoltorios que no lo reenvían devuelven «desconocida» |
| `references` | ledger: filas raíz del repositorio que nombran el digest (el máximo de filas de un mismo tipo de raíz, porque una publicación deja una fila de activo, de versión y de referencia) | usado |
| coste por GiB-mes de cada tier | configuración del despliegue | usado |
| **frecuencia de acceso observada** | inicios de cuerpos del servidor en `/repository/...`, por cuenta, repositorio solicitado, digest y hora; este proceso | parcial, no extrapolada |
| **último acceso observado** | HEAD servido o primer sondeo de cuerpo del servidor | parcial; finalizar/cancelar no cambia el instante |

La cobertura global de frecuencia y último acceso sigue siendo desconocida y
permanece en `missing_facts`. La captura funciona aunque no se configure el
asesor; la consulta HTTP de uso general pertenece a otro contrato, no se añade
aquí. No hay `usage_detail` ni consulta por ventana nueva. Este endpoint solo
muestra los totales retenidos del repositorio autorizado en `observed_usage`.
La agregación vive en memoria de este proceso, expira perezosamente a las 24
horas y retiene como máximo 10000 ventanas. Puede perder actualizaciones al
saturarse; reiniciar pierde la historia. No incluye réplicas, otras rutas ni
respuestas derivadas. El proxy cache y la hot cache del CAS no se confunden:
los contadores describen la procedencia real de la capa exterior observada,
con valores mixtos/desconocidos conservados.

La autorización/admisión, HEAD, rango, inicio, fin del servidor, fallos,
cancelaciones y bytes se distinguen en los totales. No prueban recepción,
persistencia, instalación ni ejecución del cliente. El fin/cancelación se
atribuye a su ventana de observación, no reescribe el instante de acceso.

## La decisión (núcleo puro, `src/tiering.rs`)

Los tiers se declaran de más caliente a más frío. Un tier es *elegible* si se cumplen todas sus
condiciones: edad ≥ `min_age_secs`, tamaño ≥ `min_size_bytes`, referencias ≤ `max_references`. Se
recomienda el **tier elegible más frío**; el más caliente no tiene condiciones, así que siempre hay
uno. Cada entrada cita (`reasons`) el hecho, su valor y la regla satisfecha, el motivo por el que el
siguiente tier más frío no se eligió (`colder_tier_blocked_by`) y el coste mensual estimado frente al
del tier caliente. Es una función pura: mismos hechos y misma política, mismo consejo. Tiene pruebas
unitarias y de propiedades por barrido determinista (el consejo es el tier elegible más frío; envejecer
nunca calienta; el coste recomendado nunca supera el del tier caliente; una escalera validada siempre
aconseja).

## Guard de uso opcional

Sin `[tiering.usage_guard]`, la selección anterior no cambia. Al activarlo el
operador declara los tres umbrales, sin valores implícitos:

```toml
[tiering.usage_guard]
recent_access_secs = 900
frequency_window_secs = 3600
min_observed_starts = 10
```

Son ejemplos de prueba, no una política de negocio preseleccionada. La recencia
admite 1..86400 segundos; la frecuencia, horas enteras de 3600..86400 segundos;
el mínimo de inicios es positivo. Las ventanas cuya hora inicial queda dentro
del lookback dan un límite inferior de inicios observados; también cuentan los
streams incompletos. HEAD informa recencia pero no frecuencia de streams.
Un retroceso del reloj puede dejar accesos futuros dentro de la misma hora:
el guard excluye de ambas señales toda ventana cuyo inicio o último acceso
quede en el futuro, o cuyo instante de acceso falte. No se convierte en cero
uso: sin otra señal válida, la evaluación permanece `unknown`. Una ventana
válida independiente todavía puede justificar un aplazamiento conservador.

La respuesta distingue la recomendación base de su evaluación:

- `base_recommended_tier` y `base_monthly_cost_micro`: política original,
  con coste estimado según configuración, no medido ni facturado.
- `usage_guard.state = deferred`: señal positiva de recencia o frecuencia;
  `reason` cita el valor y umbral. La recomendación efectiva pasa al tier base
  caliente y su coste se recalcula. No adelanta un tier frío.
- `usage_guard.state = unknown`: cobertura parcial sin señal positiva;
  recomendación y coste efectivos nulos, no un baseline validado ni cero uso.

La captura actual solo cubre este proceso/ruta. Por ello, sin señal positiva,
el guard no puede demostrar poco uso ni autorizar enfriamiento. Activarlo puede
aplazar indefinidamente una recomendación; esa limitación no se oculta. La edad
mínima continúa midiendo escritura/reuso. El guard solo evalúa consejo: no
concede permisos ni modifica la colocación explícita de `TieringExecutor`.

Con el guard activo, `max_response_bytes` debe alcanzar además el mínimo
calculado por `usage_guard_min_response_bytes`: serializa una envolvente guard
completa con los constructores de producción, ocho nombres de tier de 32 bytes,
cuenta de ventanas y contadores ensanchados a `u64::MAX`, costes reservados a 39
dígitos, motivos de recencia/frecuencia/Unknown, repositorio de 128 caracteres
ASCII (límite validado al crearlo) y digest/cursor SHA-512 de 135 caracteres.
La validación y `TieringAdvisor::new` rechazan un presupuesto inferior con
`usage_guard requires max_response_bytes >= N`, indicando el mínimo calculado.
No se reduce ningún contador ni se aumenta el presupuesto a escondidas. Sin
guard, el mínimo histórico de 1024 permanece válido. Esto reserva un caso
acotado completo, no garantiza que claves/digests heredados sin validación o
futuras ampliaciones arbitrarias quepan: el control dinámico y el 413 siguen.

## Configuración (`[tiering]`, validada al arrancar)

```toml
[tiering]
cost_unit = "USD"            # 1..8 alfanuméricos
max_digests = 200            # 1..=1000   digests por respuesta
max_rows = 10000             # 1..=100000 filas del ledger leídas por petición
max_response_bytes = 262144  # 1024..=4 MiB
timeout_secs = 20            # 1..=120
max_concurrent = 4           # 1..=32

[[tiering.tiers]]            # de más caliente a más frío, 1..=8
name = "hot"                 # [a-z0-9_-]{1,32}, único
monthly_cost_micro_per_gib = 23000000   # millonésimas de cost_unit, <= 1e12

[[tiering.tiers]]
name = "cold"
monthly_cost_micro_per_gib = 4000000
min_age_secs = 2592000
min_size_bytes = 1048576
max_references = 1
```

Un campo desconocido (en la sección o en un tier), un rango fuera de límites, un nombre repetido, un
tier base con condiciones, un tier más frío que cueste más o que acepte blobs más jóvenes que el
anterior impiden arrancar. Sin sección `[tiering]` no hay asesor y el endpoint responde `501
E_TIERING_UNAVAILABLE` (tras Cedar). Solo el perfil de grafo cablea el asesor.

## Respuestas

`200` con `{repository, read_only: true, cost_unit, tiers, entries, truncated, truncated_by,
next_after, rows_read, missing_facts}`; cada entrada es `advised` (con consejo) o `blob_missing` (el
ledger nombra bytes que el almacén no tiene: es un hallazgo para el scrub, no un tier). `400` entrada
mala (`after`, `limit`, parámetro desconocido); `401`; `403` sin la acción; `404` repositorio ajeno o
inexistente (idéntico); `413 E_TIERING_RESPONSE_TOO_LARGE` una sola entrada no cabe en
`max_response_bytes`; no se eliminan contadores para fabricar una respuesta pequeña.
Cuando cabe, se compacta la envoltura y se omiten citas redundantes, no HEAD,
rango, caché, resultados ni bytes. No se promete recuperar cada ventana por
este endpoint. Casos grandes (precios/contadores/nombres/citas extensos) aún
pueden exceder el límite y fallan explícitamente con 413. `429 E_TIERING_BUSY` sin plaza en el semáforo; `501`; `503 E_TIERING_FAILED`
ledger o almacén caídos (nunca una respuesta parcial que parezca completa); `504 E_TIERING_TIMEOUT`.

## Modelo de amenaza

| Amenaza | Defensa |
| --- | --- |
| Un principal sin permiso sondea tamaños, edades o digests | Cedar decide **antes** de leer el ledger o el almacén; un denegado cuesta cero lecturas y se audita `Denied` |
| Otra cuenta enumera blobs ajenos o confirma su existencia | el repositorio debe ser de la cuenta verificada (404 idéntico a la ausencia); solo se listan digests referenciados por **ese** repositorio de **esa** cuenta; el cursor `after` no escapa de la cuenta |
| El consejo se usa como puerta trasera para escribir o mover | el endpoint solo lee: no recibe cuerpo, no llama a `put`/`begin`/migración/relocalización ni a la cuarentena; una prueba compara todos los nodos de Dgraph y todo el árbol del CAS (bytes y fechas) antes y después de varias llamadas, y cuenta cero escrituras en el almacén |
| Denegación de servicio por repositorios enormes | topes validados: digests por respuesta, filas del ledger por petición (también acota el tamaño de página), bytes de respuesta, plazo y semáforo de concurrencia (`429`) |
| Un cliente que cuelga evita la auditoría | el trabajo y su auditoría (`Allowed`/`Failed`) corren en una tarea propia; el `Denied` de Cedar lo emite la propia compuerta dentro de ella |
| Un fallo se lee como «no hay nada que mover» | falla cerrado: ledger sin paginación, ledger o almacén caídos, plazo vencido: 501/503/504, nunca una lista corta |
| Una recomendación basada en datos que no existen | los hechos ausentes se declaran; una edad desconocida no satisface ninguna condición de edad |
| Configuración peligrosa o con erratas | validación al arrancar con rangos y `deny_unknown_fields`; sin tiers, sin endpoint |
| Fuga en los mensajes o la auditoría | la auditoría lleva repositorio, recuento de entradas y filas, nunca digests ni tamaños; los errores no citan datos |

## Qué no hace

No ejecuta colocaciones ni las programa, no persiste el consejo, no mira el tier actual de un blob
(el journal de ubicación no está mapeado a la escalera), no estima costes de egreso o de petición ni
la moneda real, y no ve la frecuencia de acceso. El ahorro es «coste en el tier recomendado frente al
tier más caliente», sobre tarifas de la configuración.
