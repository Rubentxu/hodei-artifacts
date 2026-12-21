# Contrato OpenAPI del plano JSON administrativo

## Una sola autoridad

El contrato servido se deriva de las anotaciones de handlers y DTOs Rust
registrados por `create_api_doc()` en `src/openapi/mod.rs`. Esa derivación es
la **única autoridad** del contrato: no hay un segundo documento que compita
con ella. `served.json` es **un snapshot generado**, no una fuente editable:
el exportador existente `examples/export_openapi.rs` produce sus bytes
deterministas. El build incrusta esos bytes y los entrega en
`GET /api-docs/openapi.json` con su digest en la cabecera
`x-openapi-sha256`; Swagger consume ese mismo recurso. El gate contrasta
exportación, snapshot y documento HTTP, byte a byte.

El alcance actual es **98 operaciones anunciadas** (el registro efímero
`GET|POST /api/v1/repositories` se retiró: 84 − 2 = 82; la lectura de
observaciones runtime de HSP-457.5 sumó una: 82 + 1 = 83; el endpoint de
herramientas MCP sumó otra: 83 + 1 = 84; las 14 operaciones condicionales
de administración IAM (`/api/v1/iam-admin/*`, HSP-582) sumaron catorce:
84 + 14 = 98; ese path responde
el 404 de una ruta inexistente y `/api/v1/catalog/repositories` queda
intacto): el catálogo derivado está
**completo para el plano JSON administrativo**, versión de contrato
estable `1.0.0` sobre OpenAPI 3.1.0, separado de la versión del binario.
Cada ruta que el router sirve queda anunciada o excluida con justificación
permanente; lo que queda fuera se excluye por su propia naturaleza, no por
trabajo pendiente: los bytes de contenido crudos y los dialectos de protocolo
no son operaciones JSON de este catálogo. El comparador de catálogo de rutas
(`tests/hsp457_1_route_catalog_contract.rs`) mantiene esa verdad a la vista en
ambas direcciones: ninguna ruta servida sin anunciar ni sin exclusión
escrita, y ninguna operación anunciada que el router no sirva.

De las 83, una es el endpoint JSON-RPC 2.0 de las herramientas MCP (`POST /api/v1/mcp/tools`): un solo método HTTP que sirve `tools/list` y `tools/call`. `tools/list` deriva su catálogo del propio snapshot embebido —cada tool se llama exactamente como el `operationId` de la operación que ejecuta, con el esquema de entrada que el contrato declara y la anotación `readOnlyHint`— y `tools/call` no abre ningún camino nuevo: delega en el handler que la ruta plana ya corre, con la credencial de quien llama, de modo que la decisión de Cedar, los refusos y los errores son los de la casa. El catálogo de este corte es solo de lectura, investigación y simulación (la simulación responde `applied` siempre false); las anotaciones orientan, nunca autorizan. El oráculo (`tests/hsp457_8_mcp_tools.rs`) mantiene el emparejamiento en ambas direcciones sobre el router real.

De las 83, dos son de la primera vertical de auditoría y fuentes: el historial
durable de la cuenta del solicitante (`GET /api/v1/audit/events`, cursor opaco
de más nuevo a más viejo, estado de entrega real por entrada —`claimed` jamás
se presenta como entregado—, cobertura y retención declaradas: el outbox no
purga y el rastro diagnóstico best-effort no es historial) y el estado de la
fuente de entrega (`GET /api/v1/observability/sources`, la cola real del
outbox en conteos del deployment y heartbeat/checkpoint declarados
desconocidos mientras ningún productor los estampe). Ambas leen el mismo
handle que drena el trabajador de entrega y responden no disponible donde un
deployment no cableó ninguno.

De las 83, una es el uso de transferencias ya registrado (`GET
/api/v1/observability/artifact-usage`): las ventanas horarias que la ruta Raw
contó por cuenta, repositorio y digest y sus totales, leídas solo para el
triple exacto del principal verificado —sin parámetro para nombrar otra
cuenta y sin recorrido del registro, que sigue privado— y con la cobertura
del productor declarada en la propia respuesta: un solo proceso, solo la ruta
Raw, retención volátil de 24 horas, descarte silencioso al llenar 10000
ventanas (limitación heredada, no corregida en este corte), reparto por
ventanas de una transferencia que cruza la hora y `completed` como cuerpo
emitido por el servidor, nunca recepción ni instalación en el cliente;
`authorized` va separado de `started`/`completed`/`failed`/`cancelled`:
autorización de descarga no es entrega.

De las 83, una es la valoración contextual de riesgo por lectura (`GET
/api/v1/risk/assessments`): el informe contextual separado de un sujeto de
la cuenta del solicitante —la dependencia medida por el grafo de impacto,
la alcanzabilidad de código y la exposición siempre `unknown` declaradas
sin productor cableado en este corte— con los contadores solo cuando el
estado los sostiene (`critical_known` incluido: `null` sin medición,
jamás un cero de cortesía) y el sujeto ajeno o inexistente en el mismo
desconocido honesto, sin oráculo de existencia. Es lectura: no toca
ninguna decisión de política y la promoción sigue decidiendo con la
traducción heredada.

De las 83, una es la lectura de las observaciones runtime ya admitidas
(`GET /api/v1/runtime/observations?artifact_hrn=...`): las observaciones del
inventario de despliegues (HSP-475) del artefacto del solicitante que siguen
asertadas en el grafo proyectado —digest efectivo acreditado solo desde el
`imageID` de un pod en ejecución, instantes de primera y última vista,
despliegue, TTL con la expiración declarada como expirada y nunca como
retirada (la expiración no retira la arista en esta versión), dueño y el
productor con la verificación que el registro admitido nombra— con el alcance
del inventario configurado (cluster, namespaces, TTL) y la cobertura
declaradas: la respuesta vacía es siempre parcial, jamás un completo
vacío —también con inventario configurado, con la ausencia desconocida
declarada—, sin inventario configurado es parcial siempre, y el artefacto ajeno responde el mismo vacío honesto que el
no observado, sin oráculo de existencia. Es solo lectura: no admite, no retira
y no toca ni el colector ni el proyector.

De las 83, dos son de la vertical de simulación y contrafactual: la pregunta
de hipótesis tipadas (`POST /api/v1/simulations`, el servidor construye el
fork, la política base, el reloj, el checkpoint y el alcance; la respuesta
lleva el read_set de la UNA ejecución y `applied` siempre false) y la misma
pregunta unida a su causa (`POST /api/v1/counterfactuals`, la investigación
de por qué y la simulación de qué cambiaría, con etiquetas epistémicas y
sello compartido). La simulación nunca muta el mundo real, y la baseline de
riesgo que ambas respuestas llevan sale de las mismas fuentes que la
promoción, con desconocido honesto cuando algo no se midió.

De las 83, tres son del corte de configuración y revisión: la lectura y la
edición parcial y condicional de la configuración declarada de un
repositorio de catálogo (`GET`/`PATCH
/api/v1/catalog/repositories/{name}/configuration`, con la vista redactada:
las claves que nombran una credencial muestran que existen, nunca su valor) y
la cola administrativa de revisión del espejo MCP (`GET
/api/v1/mcp/mirror/descriptors`, los descriptores pendientes con su detalle
completo para la inspección previa a la decisión). El `PUT` de revisión del
espejo sigue excluido con el dialecto del registro: su decisión se liga al
digest inspeccionado en el propio cuerpo.

De las 83, cinco son de la vertical de planes de almacenamiento y
operaciones reanudables. El operador fija el plan de niveles (`POST
/api/v1/storage/tiering/plans`: qué digest va a qué nivel, juzgado por el
executor con los hechos citados, sin colocar nada; el destino nunca lo nombra
la petición y el plan no lleva credenciales) y lo lee sin conocer el
identificador de la operación (`GET /api/v1/storage/tiering/plans?repository=...`:
los planes fijados del repositorio, con sus decisiones, quién decidió, la
versión del plan y el estado con camino real de cada una; alcance de la
cuenta llamante, con `truncated` cuando el lote consultado llegó lleno, sin
pretender completitud). El cliente confirma plan y
versión (`POST /api/v1/placements`: copia verificada por re-hash y conmutación
por el diario, respetando las retenciones y jamás implicando retire;
`origin_retained` es siempre true, y el resultado distingue las fases de
copiar, verificar y conmutar, con el desconocido declarado en vez de
convertirlo en un false). La reevaluación selectiva de la confianza de un
repositorio (`POST /api/v1/reevaluations`: la selección es del
repositorio llamado --versiones declaradas que ya no son las activas y
valideces vencidas--, el resto del repositorio reutilizado, con la
selección explicada sujeto a sujeto; el efecto cabalga el ciclo reactivo
del deployment, cuyo pase selectivo barre las concesiones del deployment
en un lote acotado y cuenta aparte lo que dijo, por el mismo outbox
durable). Y la consulta de cualquiera de esas
operaciones por su identidad durable (`GET /api/v1/operations/{id}`: el
estado con camino real y la retención declarada). La identidad de todas es
persistida: repetir el mismo cuerpo devuelve la MISMA operación, no una
nueva, y una operación que el reinicio dejó a medias se retoma o queda
declarada como `interrupted`; nunca desaparece.

Las formas y parámetros se describen desde los tipos y el parser reales. Los
errores de la superficie compartida son `String` con
`text/plain; charset=utf-8` que contiene texto JSON; los que un handler
construye con `serde_json::json!` se describen con su forma real. No se
convierte ese texto en un DTO JSON público ni se cambia el runtime para
ajustar la documentación. El registro en memoria no acredita persistencia
durable.

## Las acciones del descubrimiento

La respuesta de `GET /api/v1/capabilities` lleva `actions[]`: una entrada por
cada una de las 98 operaciones de este contrato, con el `operationId` exacto
del documento (la lista se deriva del snapshot embebido, no de una tabla a
mano), el `href` resuelto con el prefijo del runtime —el origen de la
petición, la base pública declarada, o la ruta a secas cuando no hay nada
contra lo que resolver—, y las `condiciones` que el servidor aplicará:
credencial, acción Cedar en la forma exacta que el autorizador evalúa,
recurso de la decisión, interruptor de configuración y características del
deployment. La entrada lleva además perfil (`admin`/`tenant`/`public`),
versión de contrato, los esquemas con nombre que el contrato declara para el
cuerpo y la respuesta, y los límites que el servidor aplica de verdad (el
tope de cuerpo que la ruta impone, el tamaño máximo de página cuando hay
paginación acotada). Lo que no existe queda ausente declarado: ninguna
entrada inventa un permiso, un límite o una operación. Las anotaciones
orientan al cliente; la autorización la decide el servidor sobre el recurso
cuando se le pide, y nada de esta lista la sustituye. El oráculo
(`tests/hsp457_8_capabilities_actions.rs`) contrasta la lista con el cable en
ambas direcciones: una operación sin entrada o una entrada sin operación es
rojo, una condición más débil que la puerta que el router corre es rojo, y un
límite declarado que el servidor no aplica es rojo.

## Honestidad del transporte

Tres garantías del cable acompañan a las 98 operaciones y no añaden
ninguna:

- **`HEAD` no lleva cuerpo, tampoco en error.** Toda superficie de
  contenido que atiende `HEAD` responde con el estado y las cabeceras del
  `GET` que refleja --tipo, `ETag`, longitud declarada--, y ni un byte de
  él. La respuesta correcta describe sin materializar; la de error es un
  estado, no un cuerpo. La disponibilidad se lee del catálogo: una
  dirección sin contenido es un rechazo honesto, nunca un `200` que
  represente que la ruta existe.
- **El preflight del navegador se responde antes de cualquier puerta.**
  La capa CORS contesta `OPTIONS` con los métodos y cabeceras que usan
  los clientes nuevos --`PATCH`, `Idempotency-Key`, la edición
  condicional con `If-Match`-- y expone `ETag` y `Location` para que un
  navegador pueda leerlos. La respuesta de la capa CORS no abre la
  superficie: la puerta administrativa sigue guardando la operación.
- **`use_schema` está declarado con su semántica real.** El esquema de
  `ValidatePolicyRequest` declara la bandera como opcional, con
  `default: true`, y `false` como comprobación solo de sintaxis que no
  lee el almacenamiento de esquemas. El runtime honra esa declaración; el
  contrato es la promesa de compatibilidad para quien la omite y para
  quien la envía.

## Validación y regeneración

La etapa `contract (openapi)` de `pipeline.kts` ejecuta
`scripts/check-openapi.sh`. Este gate valida **la autoridad derivada**:

- Usa una instalación existente de Redocly **2.90.0**, sin descargas ni
  instalación implícita, y con telemetría desactivada.
- Valida `served.json`, referencias e identidad de operaciones; conserva las
  severidades del validador y rechaza errores o informes incompletos.
- Ejecuta el exportador Rust y exige igualdad de bytes con el snapshot.
- Ejecuta las pruebas de catálogo de `openapi::tests` y las del documento
  HTTP servido en `router::openapi_tests`; cero pruebas pasadas no acredita
  el gate.

La sincronía entre lo embebido y la derivación fresca vive además en la
suite Rust del comparador, que es el juez de doble dirección: cada ruta
servida tiene que estar anunciada o excluida con justificación, y cada
operación anunciada tiene que estar servida.

Con las dependencias y la herramienta fijada ya disponibles:

```bash
REDOCLY_CLI=/ruta/a/redocly-2.90.0/bin/cli.js bash scripts/check-openapi.sh
```

El lint manual sobre el contrato corre con las mismas reglas que el gate,
porque `redocly.yaml` en la raíz del repo las declara iguales:

```bash
npx @redocly/cli lint docs/openapi/served.json
```

Para regenerar el snapshot, primero termina la exportación y después
reemplaza el archivo versionado; no lo edites durante Cargo:

```bash
mkdir -p target
cargo run --locked --offline --example export_openapi > target/openapi-preview.generated.json &&
  cp target/openapi-preview.generated.json docs/openapi/served.json
```

La suite `tests/hsp132_registry_list.rs` se retiró junto con las operaciones
del registro efímero (HSP-457.2): ya no hay una suite activa que contraste
este documento con un handler del registro. El snapshot sigue siendo la
derivación de las anotaciones y se regenera con el comando de arriba. Los
clientes frontend manuales
compilados no son SDKs generados desde este perfil y no se han migrado aquí.
`server.schema.json` de MCP sigue siendo otro contrato activo, también sin
migrar ni retirar.

## El retiro del YAML modular

El contrato modular legado (`openapi.yaml`, `bundled.yaml`, `paths/`,
`components/`) está **retirado**: la derivación de las anotaciones es la
única autoridad y no queda un segundo documento del contrato. El historial
de git preserva los ficheros eliminados.

En su último día, el YAML bundled documentaba 41 operaciones, clasificadas
contra el estado actual (router + contrato servido + exclusiones del
comparador):

- **9 vivas y anunciadas**: el contrato servido las declara hoy.
- **15 vivas y excluidas**: el router las sirve y el comparador las tiene
  declaradas como no anunciadas con justificación (el plano de datos de los
  dialectos de formato, el dialecto del registro MCP, los documentos
  well-known, y las operaciones pendientes de derivación).
- **17 fantasmas**: rutas de una gramática anterior que el router nunca
  sirvió o dejó de servir; la documentación murió con el YAML y su cita está
  en el mensaje de commit del retiro.

La superficie MCP del dialecto del registro (el protocolo v0.1 de lectura y su
publicación) no está anunciada en el contrato servido todavía; el endpoint de
las herramientas MCP sí lo está, porque es una operación JSON del plano
administrativo. Su contrato de fallos declarados vive
congelado, tal y como lo declaraban los fragmentos retirados, junto al
catálogo de modos de fallo del manejador en `tests/hsp372_mcp_registry.rs`,
que sigue atando lo declarado con lo servido en ambas direcciones.

## Qué queda pendiente

- La anotación de la superficie MCP en el contrato servido; cuando exista,
  la tabla congelada de fallos del test se re-deriva de las anotaciones y la
  comparación vuelve contra la autoridad servida.
- La paridad exhaustiva de contratos y la migración de los demás
  consumidores no quedan acreditadas por este corte.

La CI es local con PipelineK. El gate no publica releases, paquetes, SDKs ni
un portal externo; esa publicación sigue siendo una decisión separada de la
persona.
