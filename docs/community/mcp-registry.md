# Registro de descriptores MCP

Hodei ofrece un subregistro privado de descriptores `server.json` basado en el contrato de lectura MCP Registry v0.1. Es un índice de descubrimiento, no un formato de paquete ni un ejecutor de servidores MCP. La capacidad se expone separada de los formatos físicos de repositorio.

## Contrato de lectura

La API implementa las rutas de lectura/listado, detalle y versiones del contrato v0.1, con filtros y paginación, además de `POST /v0.1/validate` para validar un descriptor. La publicación es administrativa y está protegida por autenticación y autorización Cedar. El namespace del descriptor queda asociado a la cuenta que lo publica; no debe interpretarse como una identidad autenticada por el publisher oficial de MCP.

`POST /v0.1/validate` devuelve **dos** veredictos, porque son dos preguntas distintas: `valid` dice si el documento es un `server.json` del contrato upstream (semántica del contrato), y `publishable` dice si este registro lo aceptaría, que es una cosa más estricta (el perfil cerrado de la sección siguiente).

## El perfil de publicación es cerrado

El perfil de publicación está **cerrado y declarado**: el conjunto de propiedades que el publicador puede fijar es enumerable, y todo lo que queda fuera se rechaza **antes de escribir nada**. El motivo es que la garantía de «este registro no guarda credenciales» solo es demostrable si no existe ninguna ranura donde escribir texto libre: una heurística sobre patrones de texto no es una garantía, y por eso el registro no la aplica.

El descriptor se construye desde **valores controlados** (los decide el registro o el camino de la publicación) y **ranuras de referencia** (apuntan a algo que ya existe y se ha verificado). El documento que se almacena es el que compone el registro: los bytes del publicador no se guardan nunca.

### Lo que se acepta

| Propiedad | Tipo | Regla |
| --- | --- | --- |
| `$schema` | valor controlado | Solo el schema del contrato (`2025-12-11`). |
| `name` | valor controlado | El nombre del camino de la publicación; su namespace es el de la cuenta. |
| `version` | valor controlado | La versión del camino; una versión, no un rango. |
| `description` | valor controlado | La compone el registro a partir del nombre. El publicador no escribe prosa: si la envía tiene que ser exactamente la compuesta, y si la omite la compone el registro. |
| `websiteUrl` | ranura de referencia | Una dirección `http`/`https` sin credenciales, sin consulta y sin fragmento. |
| `packages` | ranuras de referencia | Cada paquete acepta `registryType`, `identifier`, `version`, `fileSha256`, `registryBaseUrl` y `transport` (solo `type`, y solo `stdio`). |
| `remotes` | ranuras de referencia | Cada remoto acepta `type` (`streamable-http` o `sse`) y `url`, con las mismas reglas de dirección. |

### Lo que se rechaza, y por qué

| Se rechaza | Por qué |
| --- | --- |
| `title`, `_meta`, `icons`, `repository` | Son propiedades del contrato upstream que este perfil no admite: `_meta` e `icons` son texto libre, y `repository` describe el origen del código, que este registro no conoce. |
| Una `description` escrita por el publicador | Es la ranura donde una credencial se escribiría; el registro compone la suya. |
| `headers` de un remoto o de un transporte | Es la ranura donde una credencial se escribiría. |
| `variables` de un remoto | Un valor por defecto o un placeholder es texto libre del publicador. |
| `environmentVariables`, `packageArguments`, `runtimeArguments`, `runtimeHint` de un paquete | Ranuras de valores que escribe el publicador. |
| Una dirección con credenciales, con consulta o con fragmento | Una ranura de referencia que lleva credenciales no es una referencia. |
| Cualquier propiedad que no esté en la tabla de arriba | El perfil es cerrado: lo que no está declarado no se escribe. |

### El rechazo

La publicación que no encaja en el perfil se rechaza con `422 Unprocessable Entity` y con la forma de la API del contrato: `application/problem+json` con `detail` y `errors[]`, donde cada error trae `path` (el puntero JSON de la propiedad), `message`, `severity` y `reference` (`mcp-closed-profile` para el perfil, el identificador del schema para el contrato).

El rechazo ocurre **antes de la primera escritura**: no se crea el repositorio del registro de la cuenta, no se escribe ninguna fila del catálogo (activo, versión ni referencia) y no se escribe ningún byte en el almacén de contenido. La cobertura de esa no-persistencia está en `tests/hsp372_mcp_registry.rs` (`a_document_outside_the_closed_profile_leaves_no_trace`).

### Subconjunto respecto al contrato upstream v0.1

**La lectura no es un subconjunto**: el listado, el detalle, las versiones, el cursor y los filtros hablan el dialecto v0.1, y un cliente escrito para el contrato encuentra aquí lo que espera.

**La publicación sí es un subconjunto**, y se declara: este registro no acepta `title`, `_meta`, `icons`, `repository`, las cabeceras, las variables, los argumentos ni la prosa de la descripción. Un cliente que reenvíe tal cual un `server.json` del contrato upstream con cualquiera de esas propiedades será rechazado con `422` y con el motivo en la respuesta.

## Namespace

El namespace se deriva del `AccountId` respetando mayúsculas y minúsculas y sustituyendo cada `_` por `.`; los demás caracteres se conservan. Por ejemplo, `Acme`, `acme`, `acme_team` y `acme-team` producen respectivamente `Acme`, `acme`, `acme.team` y `acme-team`. La transformación es reversible porque `.` no es válido en un `AccountId`. Se admiten identificadores de hasta 128 caracteres, incluidos guiones bajos consecutivos (puntos consecutivos en el namespace).

Esta regla cambia la normalización anterior: los descriptores publicados con el namespace antiguo de cuentas con mayúsculas o `_`, o con guiones finales, pueden necesitar migración. No hay alias ni migración automáticos: antes de actualizar hay que inventariar y resolver las colisiones existentes y migrar los descriptores de forma explícita; no debe asumirse compatibilidad de lectura o publicación para sus nombres antiguos.

## Resolución de los paquetes

Los descriptores se validan y pueden referenciar paquetes alojados en Hodei. Si un paquete está alojado, la referencia se resuelve contra el artefacto existente y su digest se comprueba; una URL HTTP remota o una referencia a un paquete externo se mantiene explícitamente como externa, no se presenta como contenido alojado ni se copia al CAS.

## Límites

- La compatibilidad comprobada es de protocolo con MCP Registry v0.1. No se afirma integración nativa con el SDK/cliente oficial ni autenticación de publishers oficiales.
- Hodei descubre descriptores; no ejecuta herramientas ni servidores MCP y no almacena credenciales de estos.
- Se referencian los formatos de paquete ya existentes. Este subregistro no crea un formato de repositorio ni otro formato de paquete.
- Cargo y NuGet alojados se verifican contra el repositorio y la ruta de descarga indicados; las referencias locales a repositorios proxy o de grupo se rechazan explícitamente porque su resolución gobernada todavía no está verificada por este registro. El schema fijado permite `cargo` como cadena de `registryType`, aunque no lo enumere entre sus ejemplos.
- Las referencias MCPB locales a Raw se rechazan con `422`: Raw registra el digest como versión de catálogo y no aporta una asociación confiable entre la versión MCPB declarada y el artefacto. Comprobar la ruta y el digest no demuestra esa asociación, que tampoco puede inferirse de la ruta sin un contrato adicional. Esta restricción es un bloqueo de la funcionalidad MCPB alojada, no su implementación; las referencias MCPB externas siguen siendo externas y no verificadas.
- La ruta OCI es la que el contrato declara y el digest es el del manifiesto del catálogo; en esta tarea el cliente de OCI no se ha ejercitado como cliente nativo: la evidencia de AC3 es de npm.

## Evidencia

### El consumidor

`tests/consumer/mcp-registry-consumer.mjs` es un **programa fuera del repositorio**: node y npm, HTTP y el cliente real, sin una línea del código Rust de Hodei. Hace cuatro cosas:

1. lista el subregistro con `GET /v0.1/servers` (el dialecto del contrato);
2. resuelve el descriptor con `GET /v0.1/servers/{name}/versions/{version}`;
3. descarga el tarball del paquete y comprueba que sus bytes **hashean al SHA-256 que declara el descriptor**;
4. lo instala con `npm install <tarball-url>` y comprueba la versión instalada.

Cómo se ejecuta (contra un servicio ya levantado):

```bash
HODEI_BASE_URL=http://127.0.0.1:3000 \
HODEI_TOKEN=<bearer> \
HODEI_SERVER=acme/weather \
node tests/consumer/mcp-registry-consumer.mjs
```

El informe JSON sale por la salida estándar y la traza por la estándar de error; el código de salida es 0 con el veredicto `PASS`.

### La prueba de extremo a extremo

`tests/hsp372_mcp_consumer_it.rs` es la prueba que monta el recorrido entero: levanta el **binario real** sobre un **Dgraph real**, publica el paquete con el **cliente npm real**, publica el descriptor por HTTP (con Cedar real) y ejecuta el consumidor de arriba. Es un target `*_it`: sin `HODEI_GRAPH_IT_ENDPOINT` se salta a sí mismo (el gate del pipeline declara `NOT_RUN`), y sin `node` o `npm` **falla**, porque un cliente que no está nunca es un verde.

```bash
HODEI_GRAPH_IT_ENDPOINT=127.0.0.1:19080 \
HODEI_GRAPH_IT_USER=groot \
HODEI_GRAPH_IT_PASSWORD=password \
HODEI_GRAPH_IT_ADMIN=127.0.0.1:18098 \
cargo test --test hsp372_mcp_consumer_it -- --test-threads=1 --nocapture
```

La salida de la última ejecución real está en [`evidence/mcp-registry-consumer-hsp372.txt`](../../evidence/mcp-registry-consumer-hsp372.txt), con el comando, las versiones y el hash que se comprobó.

La cobertura automatizada de publicación autenticada, namespace/permisos, validación, paginación, distinción entre referencias externas y artefactos alojados, no-persistencia del perfil cerrado, y descubrimiento/obtención de un paquete npm por un consumidor de protocolo está en `tests/hsp372_mcp_registry.rs`.
