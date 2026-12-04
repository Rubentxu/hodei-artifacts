# Registro de descriptores MCP

Hodei ofrece un subregistro privado de descriptores `server.json` basado en el contrato de lectura MCP Registry v0.1. Es un índice de descubrimiento, no un formato de paquete ni un ejecutor de servidores MCP. La capacidad se expone separada de los formatos físicos de repositorio.

## Contrato de lectura

La API implementa las rutas de lectura/listado, detalle y versiones del contrato v0.1, con filtros y paginación, además de `POST /v0.1/validate` para validar un descriptor. La publicación es administrativa y está protegida por autenticación y autorización Cedar. El namespace del descriptor queda asociado a la cuenta que lo publica; no debe interpretarse como una identidad autenticada por el publisher oficial de MCP.

`POST /v0.1/validate` devuelve **dos** veredictos, porque son dos preguntas distintas: `valid` dice si el documento es un `server.json` del contrato upstream (el veredicto del contrato: el esquema y sus reglas semánticas), y `publishable` dice si este registro lo aceptaría, que es una cosa más estricta (el perfil cerrado de la sección siguiente).

### Divergencias respecto al upstream, declaradas

- **La validación exige credencial.** El upstream expone `POST /v0.1/validate` sin autenticación; aquí la superficie entera está autenticada, porque un registro privado que valida documentos de cualquiera es un registro que publica reglas de otro. **Consecuencia práctica:** `mcp-publisher validate` no puede usar esta ruta tal cual: necesita un token de portador, y la ruta no acepta el flujo de autenticación del CLI del upstream.
- **El contrato no cierra la raíz.** El `valid` de aquí es el veredicto del contrato upstream —el esquema y sus reglas semánticas—, y el esquema del contrato deja la raíz abierta: el `ServerDetail` del OpenAPI del upstream no declara `additionalProperties: false`, así que un publicador del upstream puede llevar sus propias anotaciones. La raíz la cierra el **perfil cerrado** de la publicación, y por eso un documento con una propiedad desconocida sale con `valid: true` y `publishable: false`.
- **`include_deleted` no hace nada.** El registro no borra: un descriptor publicado lo está para siempre, y la superficie raw tampoco puede borrar en el repositorio de los descriptores (es una clave reservada). La bandera se parsea (un valor que no es booleano es un `400`) para no rechazar al cliente del contrato, y no cambia la respuesta.
- **El orden de las versiones.** El listado se ordena por nombre y luego por versión **como texto**, en ascendente: es lo que hace el upstream, y por eso `1.10.0` va antes que `1.2.0` y el primer resultado de un servidor no es necesariamente su última versión. El detalle de las versiones de un servidor (`GET /v0.1/servers/{name}/versions`) sí se ordena por **fecha de publicación, de la más reciente a la más antigua**, como lo hace el upstream. Aquí la fecha de publicación es el `updated_at` del activo del catálogo, y es el mismo instante que la publicación porque un descriptor publicado es **inmutable**: republicar la misma versión con otro documento es un `409`, y republicarla con el mismo documento no es una publicación nueva (no se escribe nada y el instante no se mueve). Por eso las versiones no se comparan como texto: `10.0.0` no es más antigua que `2.0.0`, se publicó después.

### La forma del veredicto

Los problemas se devuelven con la forma del upstream: `type`, `path`, `message`, `severity` y `reference`.

- `type` es la clase del problema, con el vocabulario del upstream: `schema` (el esquema del contrato), `semantic` (el significado: un rango, la palabra reservada, un nombre que no es un nombre) o `linter` (las reglas de este registro, que no son las del contrato). El upstream tiene además `json`, para un documento que no se puede leer como JSON; este registro **no lo emite nunca**: un cuerpo que no es JSON se rechaza con `400` antes de validar, y un JSON que no es un objeto es un problema de esquema.
- `path` se escribe como el upstream lo escribe: `packages[0].transport.url`, `version`, `name`. No es un puntero JSON.
- `reference` es **la regla que lo rechazó**, como en el upstream: el camino de la regla del esquema (`packages[0].transport/type`, `version/required`), el nombre de la regla del upstream para los semánticos (`version-looks-like-range`, `reserved-version-string`, `invalid-server-name`) y `mcp-closed-profile` para los del perfil de este registro.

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
| `packages` | ranuras de referencia | Cada paquete acepta `registryType`, `identifier`, `version`, `fileSha256`, `registryBaseUrl` y `transport` (solo `type`, y solo `stdio`), con las reglas de la tabla siguiente. |
| `remotes` | ranuras de referencia | Cada remoto acepta `type` (`streamable-http` o `sse`) y `url`, con las mismas reglas de dirección. |

### Las ranuras de un paquete, cerradas una por una

| Ranura | Regla | Por qué |
| --- | --- | --- |
| `registryType` | Uno de `npm`, `pypi`, `cargo`, `nuget`, `oci`, `mcpb`: la enumeración del despliegue. | Un tipo que este despliegue no conoce no se puede resolver, y un tipo libre es texto libre. |
| `identifier` | Un **nombre** de ese ecosistema, con la gramática que el propio ecosistema le da a sus nombres (npm: el nombre y su ámbito; PyPI: el nombre del proyecto; Cargo: el nombre del crate; NuGet: el identificador del paquete; OCI: la clave del repositorio de este despliegue que guarda la imagen, con la gramática de las claves de repositorio: sin barra, sin dos puntos y sin arroba). Cuando el tipo es `mcpb`, el identificador es una **dirección** y se comprueba como tal. | El identificador es una ranura de referencia: nombra un paquete que existe. Un texto libre en esta ranura es donde se escondería una credencial. |
| `version` | Una versión y no un rango (`^1.0.0`, `~1.0.0`, `>=1.0.0`, `1.x`, `latest` y `1.0.0 || 2.0.0` se rechazan). | Un rango nombra varias versiones a la vez, y no hay versión que publicar. |
| `registryBaseUrl` | Una dirección `http`/`https` sin credenciales, sin consulta y sin fragmento. | Una ranura de referencia que lleva credenciales no es una referencia. |
| `fileSha256` | Un digest SHA-256 (64 dígitos hexadecimales). | Un digest que no es un digest no verifica nada. |
| `transport` | Solo `type`, y solo `stdio`. | Un transporte con cabeceras o con argumentos es una ranura de valores del publicador. |

### Lo que se rechaza, y por qué

| Se rechaza | Por qué |
| --- | --- |
| `title`, `_meta`, `icons`, `repository` | Son propiedades del contrato upstream que este perfil no admite: `title`, `_meta` e `icons` son texto libre, y `repository` describe el origen del código, que este registro no conoce. |
| Una `description` escrita por el publicador | Es la ranura donde una credencial se escribiría; el registro compone la suya. |
| `headers` de un remoto o de un transporte | Es la ranura donde una credencial se escribiría. |
| `variables` de un remoto | Un valor por defecto o un placeholder es texto libre del publicador. |
| `environmentVariables`, `packageArguments`, `runtimeArguments`, `runtimeHint` de un paquete | Ranuras de valores que escribe el publicador. |
| Una dirección con credenciales, con consulta o con fragmento | Una ranura de referencia que lleva credenciales no es una referencia. |
| Un `registryType` que no es de la enumeración del despliegue | El registro no sabe resolverlo. |
| Un `identifier` que no es un nombre de su ecosistema (o una dirección, si es `mcpb`) | Un identificador libre es donde se escondería una credencial. |
| Una `version` de paquete que es un rango | Un rango no es una versión. |
| Un `fileSha256` que no es un digest | Un digest que no es un digest no verifica nada. |
| Cualquier propiedad que no esté en la tabla de arriba | El perfil es cerrado: lo que no está declarado no se escribe. |

### El rechazo

La publicación que no encaja en el perfil se rechaza con `422 Unprocessable Entity` y con la forma de la API del contrato: `application/problem+json` con `detail` y `errors[]`, donde cada error trae `type`, `path`, `message`, `severity` y `reference` (`mcp-closed-profile` para el perfil, el camino de la regla del esquema o el nombre de la regla del upstream para el contrato).

El rechazo ocurre **antes de la primera escritura**: no se crea el repositorio del registro de la cuenta, no se escribe ninguna fila del catálogo (activo, versión ni referencia) y no se escribe ningún byte en el almacén de contenido. La cobertura de esa no-persistencia está en `tests/hsp372_mcp_registry.rs` (`a_document_outside_the_closed_profile_leaves_no_trace` y `a_credential_in_a_free_slot_of_a_package_leaves_no_trace`), y también contra el grafo real en `tests/hsp372_mcp_consumer_it.rs`.

### Lo que se sirve, y cómo se sabe lo que se sirve

La superficie de lectura **no sirve cualquier fichero que haya bajo `servers/`**: sirve solo los que llevan la marca de un descriptor. Un fichero es un descriptor cuando está **en la ruta de un descriptor** (`servers/{namespace}/{nombre}/{version}/server.json`) **y** lleva las coordenadas de ese descriptor (el nombre del servidor y su versión). Ese par es la marca: la superficie raw nombra un activo por su propia ruta y por su propio digest, de modo que un fichero escrito por otra superficie no puede llevar la marca, sean cuales sean sus bytes.

Además, la clave de repositorio del registro de descriptores (`mcp-registry`) es **reservada**: la superficie raw la rechaza al publicar y al borrar, con un `403`. Son dos puertas: la marca protege la lectura y la reserva protege la escritura.

Por eso la afirmación «el documento que se almacena es el que compone el registro» es exacta **para lo que se sirve**: lo que la publicación del subregistro compone es lo que se guarda y lo que se lee; nada más se guarda en esa clave ni se sirve desde ella.

### Subconjunto respecto al contrato upstream v0.1

**La lectura no es un subconjunto**: el listado, el detalle, las versiones, el cursor y los filtros hablan el dialecto v0.1, y un cliente escrito para el contrato encuentra aquí lo que espera. El listado se ordena como el del upstream (por nombre y por versión como texto, en ascendente), el detalle de las versiones se ordena por fecha de publicación de la más reciente a la más antigua, y la versión `latest` es la que se publicó por última vez.

**La publicación sí es un subconjunto**, y se declara: este registro no acepta `title`, `_meta`, `icons`, `repository`, las cabeceras, las variables, los argumentos ni la prosa de la descripción. Un cliente que reenvíe tal cual un `server.json` del contrato upstream con cualquiera de esas propiedades será rechazado con `422` y con el motivo en la respuesta.

## Namespace

El namespace se deriva del `AccountId` respetando mayúsculas y minúsculas y sustituyendo cada `_` por `.`; los demás caracteres admitidos (los alfanuméricos y el guion) se conservan. Por ejemplo, `Acme`, `acme`, `acme_team` y `acme-team` producen respectivamente `Acme`, `acme`, `acme.team` y `acme-team`. La transformación es reversible porque `.` no es válido en un `AccountId`. Se admiten identificadores de hasta 128 caracteres, incluidos guiones bajos consecutivos (puntos consecutivos en el namespace).

El `AccountId` tiene que caber en esa gramática: el primer carácter alfanumérico y el resto alfanumérico, `_` o `-`. Una cuenta con otro carácter no tiene namespace propio, y su publicación se rechaza con un `403` en vez depublicar en el namespace de otro.

Esta regla cambió antes de que el registro publicara nada: no hay descriptores publicados con un namespace antiguo, no hay alias ni migración que hacer, y no debe asumirse compatibilidad de lectura o publicación para nombres de una normalización anterior.

## Resolución de los paquetes

Los descriptores se validan y pueden referenciar paquetes alojados en Hodei. Un paquete es **alojado** cuando su dirección base es la de este despliegue (la comparación es por origen, y no por ruta); entonces tiene que declarar la versión y el digest del fichero, se resuelve contra el artefacto existente y su digest se compara con el declarado: si no coincide, la publicación se rechaza con `422`. Una URL HTTP remota o una referencia a un paquete externo se mantiene explícitamente como externa, no se presenta como contenido alojado ni se copia al CAS.

## Límites

- La compatibilidad comprobada es de protocolo con MCP Registry v0.1. No se afirma integración nativa con el SDK/cliente oficial ni autenticación de publishers oficiales: la capacidad se declara `protocol_only` y `accredited_with_native_client` es `false`.
- Hodei descubre descriptores; no ejecuta herramientas ni servidores MCP y no almacena credenciales de estos.
- La garantía de que este registro no guarda credenciales es **estructural**: no hay ninguna ranura donde escribir texto libre, y lo que se almacena es el documento que compone el registro. No es una promesa absoluta frente a un secreto escondido en un nombre o en una ruta: es la limitación de toda lista blanca por ranura.
- `include_deleted` es un no-op declarado: el registro no borra y la bandera no cambia la respuesta.
- Se referencian los formatos de paquete ya existentes. Este subregistro no crea un formato de repositorio ni otro formato de paquete.
- Cargo y NuGet alojados se verifican contra el repositorio y la ruta de descarga indicados; las referencias locales a repositorios proxy o de grupo se rechazan explícitamente porque su resolución gobernada todavía no está verificada por este registro. El schema fijado permite `cargo` como cadena de `registryType`, aunque no lo enumere entre sus ejemplos.
- Las referencias MCPB locales a Raw se rechazan con `422`: Raw registra el digest como versión de catálogo y no aporta una asociación confiable entre la versión MCPB declarada y el artefacto. Comprobar la ruta y el digest no demuestra esa asociación, que tampoco puede inferirse de la ruta sin un contrato adicional. Esta restricción es un bloqueo de la funcionalidad MCPB alojada, no su implementación; las referencias MCPB externas siguen siendo externas y no verificadas.
- Un paquete OCI de este registro nombra el **repositorio de la cuenta que guarda la imagen**, con la gramática de las claves de repositorio, y se resuelve contra el manifiesto que ese repositorio sirve: la dirección base tiene que ser la raíz de la superficie OCI de este despliegue (`/` o `/v2`) y el digest es el del manifiesto del catálogo. En esta tarea el cliente de OCI no se ha ejercitado como cliente nativo: la evidencia de AC3 es de npm.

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
HODEI_GRAPH_IT_ENDPOINT=127.0.0.1:19391 \
HODEI_GRAPH_IT_USER=groot \
HODEI_GRAPH_IT_PASSWORD=password \
HODEI_GRAPH_IT_ADMIN=127.0.0.1:19390 \
HODEI_REQUIRE_IT=1 CARGO_TARGET_DIR=$PWD/target \
cargo test --test hsp372_mcp_consumer_it -- --test-threads=1 --nocapture
```

Los puertos son los del alpha de la corrida que esta en la evidencia; sin `HODEI_GRAPH_IT_ENDPOINT` la prueba se salta a si misma, y con `HODEI_REQUIRE_IT=1` ese salto es un fallo en vez de un verde.

La salida de la última ejecución real está en [`evidence/mcp-registry-consumer-hsp372.txt`](../../evidence/mcp-registry-consumer-hsp372.txt), con el comando, las versiones y el hash que se comprobó.

La cobertura automatizada de publicación autenticada, namespace/permisos, validación (con credencial y sin credencial), paginación, distinción entre referencias externas y artefactos alojados, no-persistencia del perfil cerrado, inmutabilidad del descriptor y el instante que ordena las versiones, comprobación del almacén de contenido contra un almacén que ya tiene bytes, rechazo de lo que escribe otra superficie, y descubrimiento/obtención de un paquete npm por un consumidor de protocolo está en `tests/hsp372_mcp_registry.rs`.

El rechazo del namespace de otra cuenta se mide con un principal que tiene **todos** los permisos que pide la publicación: un `403` que depende de que al principal le falte un permiso no demuestra nada. Lo mismo vale para la reserva de la clave del registro de descriptores en la superficie raw, que se mide con un principal que puede escribir en cualquier repositorio y con el control de que la misma ruta se publica en otro repositorio.
