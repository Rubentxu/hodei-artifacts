# Registro de descriptores MCP

Hodei ofrece un subregistro privado de descriptores `server.json` basado en el contrato de lectura MCP Registry v0.1. Es un índice de descubrimiento, no un formato de paquete ni un ejecutor de servidores MCP. La capacidad se expone separada de los formatos físicos de repositorio.

## Contrato de lectura

La API implementa las rutas de lectura/listado, detalle y versiones del contrato v0.1, con filtros y paginación, además de `POST /v0.1/validate` para validar un descriptor. La publicación es administrativa y está protegida por autenticación y autorización Cedar. El namespace del descriptor queda asociado a la cuenta que lo publica; no debe interpretarse como una identidad autenticada por el publisher oficial de MCP.

`POST /v0.1/validate` devuelve **dos** veredictos, porque son dos preguntas distintas: `valid` dice si el documento es un `server.json` del contrato upstream (el veredicto del contrato: el esquema y sus reglas semánticas), y `publishable` dice si el documento encaja en el **perfil cerrado** de este registro, que es una cosa más estricta (la sección siguiente). `publishable` no es una promesa de que la publicación vaya a salir: el veredicto no ve el camino de la publicación, ni el namespace de la cuenta que publica, ni si los paquetes que el descriptor apunta existen de verdad o su digest cuadra.

### Divergencias respecto al upstream, declaradas

- **La validación exige credencial.** El upstream expone `POST /v0.1/validate` sin autenticación; aquí la superficie entera está autenticada, porque un registro privado que valida documentos de cualquiera es un registro que publica reglas de otro. **Consecuencia práctica:** `mcp-publisher validate` no puede usar esta ruta tal cual: necesita un token de portador, y la ruta no acepta el flujo de autenticación del CLI del upstream.
- **El contrato no cierra la raíz.** El `valid` de aquí es el veredicto del contrato upstream —el esquema y sus reglas semánticas—, y el esquema del contrato deja la raíz abierta: el `ServerDetail` del OpenAPI del upstream no declara `additionalProperties: false`, así que un publicador del upstream puede llevar sus propias anotaciones. La raíz la cierra el **perfil cerrado** de la publicación, y por eso un documento con una propiedad desconocida sale con `valid: true` y `publishable: false`.
- **`include_deleted` no hace nada.** El registro no borra: un descriptor publicado lo está para siempre, y la superficie raw tampoco puede borrar en el repositorio de los descriptores (es una clave reservada). La bandera se parsea (un valor que no es booleano es un `400`) para no rechazar al cliente del contrato, y no cambia la respuesta.
- **El empate de precedencia es una divergencia declarada: el upstream se contradice.** Entre dos versiones de igual precedencia (mismo `mayor.menor.parche` y mismo prerelease: solo difieren en los metadatos de build, o en el prefijo `v`), el upstream **no tiene una sola respuesta**: al **publicar** conserva la marca en la primera publicada del grupo (su camino de publicación solo desmarca al incumbent cuando la comparación es estrictamente mayor), y al **recalcular** —que pasa al editar un descriptor o al cambiarle el estado— se queda con la **más reciente** del grupo empatado (`pickLatestVersion` pliega sobre las versiones en el orden del listado, `published_at` descendente, y solo sustituye con un `>` estricto, así que en un empate se queda con la que ya tenía, que es la más reciente). Este registro **reproduce el estado del camino de publicación**, que es el estado estable y el único que se da sin editar nada: calcula la `latest` en cada lectura, sin guardar marca, y por eso el empate de precedencia lo gana **la publicación más antigua del grupo**. La diferencia con el camino de recálculo del upstream queda declarada aquí, y no es observable desde este registro porque aquí no hay recálculo: la `latest` se recalcula en cada lectura y siempre con la misma regla.
- **El orden y la `latest` son dos cosas.** El listado se ordena por nombre y luego por versión **como texto**, en ascendente: es lo que hace el upstream, y por eso `1.10.0` va antes que `1.2.0` y el primer resultado de un servidor no es necesariamente su última versión. El detalle de las versiones de un servidor (`GET /v0.1/servers/{name}/versions`) sí se ordena por **fecha de publicación, de la más reciente a la más antigua**, como lo hace el upstream. Aquí la fecha de publicación es el `updated_at` del activo del catálogo, y es el mismo instante que la publicación porque un descriptor publicado es **inmutable**: republicar la misma versión con otro documento es un `409`, y republicarla con el mismo documento no es una publicación nueva (no se escribe nada y el instante no se mueve). Por eso las versiones no se comparan como texto: `10.0.0` no es más antigua que `2.0.0`, se publicó después.
- **La `latest` se elige con la regla del upstream, que no es la de la fecha.** Dos versiones semánticas se comparan como semánticas; una versión semántica **gana siempre** a una que no lo es; y dos versiones que no son semánticas se ordenan por la fecha de publicación. Una versión semántica son tres partes (`mayor.menor.parche`), con un prefijo `v` opcional y un prerelease y un build opcionales. **Los metadatos de build no cuentan en la precedencia**: el upstream compara con `golang.org/x/mod/semver`, cuya comparación recorre el mayor, el menor, el parche y el prerelease y **descarta el build**, así que `1.0.0+build.7` y `1.0.0` tienen la misma precedencia. **En un empate de precedencia gana la publicación más antigua del grupo** (la que se publicó primero), y el motivo es que esa es la marca que el upstream deja tras publicar: su camino de publicación decide con el incremental `isNewLatest = CompareVersions(...) > 0` y **solo desmarca al incumbent cuando la comparación es estrictamente mayor**, así que en un empate el incumbent —la primera publicada del grupo— conserva la marca. Entre dos versiones semánticas la comparación del upstream no mira la fecha, de modo que el empate es un empate de verdad. Una versión **con metadatos de build es admisible**: el esquema del upstream no pone patrón a la versión y su propio OpenAPI documenta una (`1.0.0+20130313144700`). Por eso la `latest` **puede no ser la primera de la lista**: con `2.0.0` publicado antes que `1.0.0`, la lista empieza por `1.0.0` y la `latest` es `2.0.0`. Los tres puntos del dialecto que hablan de la última versión (el filtro `version=latest`, el detalle de `latest` y la marca `isLatest` del `_meta`) dicen lo mismo, porque salen de la misma regla.

### La paginación camina por identidad, no por el mundo

Los tres listados de la superficie —el registro privado, el **espejo** y el **grupo de los catálogos**— comparten la misma marcha de páginas, y la marcha no materializa el catálogo para servir una página: el **handler pide al catálogo una página**, y el catálogo entrega una **ventana acotada** a la vez (HSP-387). Un catálogo con más descriptores de los que un listado entero puede cargar sigue listándose; el listado de un catálogo grande no deja de funcionar.

- **El cursor es la identidad, no un desplazamiento.** El `cursor` de la consulta y el `nextCursor` del metadata nombran la identidad del último registro servido (`nombre:versión`). La página que sigue empieza **estrictamente detrás** de esa identidad, en el mismo orden del contrato (nombre, versión como texto). Por eso un insert que cae detrás del cursor no vuelve nunca (ya pasó), un insert que cae delante aparece en su página sin empujar las demás, y un paseo que cruza páginas **no repite ni salta** una coordenada.
- **El `nextCursor` solo se nombra cuando hay algo detrás.** Un paseo que agotó el catálogo no nombra continuación. Si una página llena cae exactamente en el final del catálogo, pedir la siguiente devuelve la página vacía y sin cursor: es el precio honesto de no adivinar. Y cuando el **presupuesto de la petición** se agota con la página a medias, el paseo corta y nombra su continuación igualmente: el cursor es entonces la identidad de la **última fila examinada**, servida o descartada, y la página que sigue empieza estrictamente detrás de ella — el paseo entre peticiones no repite ni salta una fila (HSP-394).
- **Los filtros se deciden por registro, mientras la marcha camina** (`search`, `version`, `updated_since`), y la regla de la `latest` se pregunta **por la identidad del nombre** — las filas de ese nombre, alcanzadas por la clave canónica del paquete — nunca sobre el catálogo entero. La marca `isLatest` es una afirmación sobre **los nombres que la página sirve**, no sobre el filtro: el listado la calcula con una lectura exacta por nombre distinto devuelto, con o sin el filtro `version`, y así el listado ordinario y el filtro de versión exacta contestan la misma marca que `version=latest` (HSP-394).
- **La autorización y el filtro de cuenta ocurren antes de devolver.** Cedar decide sobre el repositorio antes de leer, y la cuenta entra **dentro de la consulta** del catálogo: un nombre que el lector no puede ver no vuelve, ni siquiera por el cursor.
- **La página del grupo compone por identidad.** Cada miembro del grupo camina sus propias ventanas detrás del mismo cursor, y la página compone la coordenada identidad-menor que los miembros contienen: el primero que la contiene la sirve, y el que la contiene con otro contenido es una **colisión nombrada**, una vez, en la página donde sus coordenadas caen. La composición de una coordenada depende solo de ella, así que las colisiones de HSP-383 conviven con la paginación sin duplicar ni saltar coordenadas.
- **Límites declarados de la marcha.** Cada página cuesta **hasta dos consultas DQL**: la de la ventana del catálogo y, cuando el corte de la ventana parte un grupo de un mismo nombre, la lectura exacta que lo repara — en los corpora medidos (un nombre, una versión) eso ocurre en cada página llena. El p95 medido es el de la **marcha entera de una página** (`assets_page`, las dos consultas incluidas): no hay cronómetro que esconda la reparación. La latencia crece con el tamaño del catálogo (medido sobre Dgraph real, misma máquina, mismo caso: p95 de página **200,3 ms** con un corpus de 3.000 filas y **476,6 ms** con uno de 20.001; la corrida atribuida está en [`evidence/mcp-pagination-it-hsp387.txt`](../../evidence/mcp-pagination-it-hsp387.txt), y la IT `hsp387_mcp_pagination_it` se corre aparte). El listado del **espejo** camina las filas de los **documentos** del fabricante —las que llevan la identidad en sus coordenadas— y lee los **registros compañeros agrupados** (HSP-394): los documentos de un nombre que caen en una ventana comparten la lectura de sus registros, una lectura por la clave canónica del paquete en vez de una lectura de camino por versión; un nombre con una sola fila en la ventana conserva su lectura exacta, que agrupar no abarata. Un documento cuyo registro no está no se sirve a medias. El listado privado exige que la identidad de la fila y la del camino del descriptor coincidan: un activo que no es un descriptor de este registro se consume y se deja atrás, y nunca vuelve por el cursor.
- **El presupuesto de una petición.** La marcha de una petición tiene un presupuesto de **cincuenta veces el límite de la página** en filas del catálogo, y la comprobación del presupuesto cae en **fronteras de ventana** — así que una petición puede examinar hasta el presupuesto **más una ventana de holgura**: la ventana que estaba caminando cuando el presupuesto se agotó la termina (HSP-394). El presupuesto gobierna también el **relleno de las ventanas de los miembros del grupo**: cada tirón descuenta las filas que examinó, y sin presupuesto no hay tirón — un miembro inundado de filas sin registro queda bloqueado en su frontera en vez de recorrer su catálogo entero por bloques. Un filtro que descarta casi todo —una `search` sin resultados, un espejo lleno de filas no servibles— no puede hacer que una petición recorra el catálogo entero: el coste sobrante se reparte en las peticiones que siguen el cursor, una cota por petición. La composición del grupo corta siempre **en la frontera de una identidad**, nunca dentro de una, así que las colisiones de cada coordenada compuesta quedan registradas antes del corte; cuando el presupuesto corta, el cursor nombra la identidad de la última coordenada compuesta — o la frontera compartida de los miembros bloqueados, cuando esa frontera avanza el paseo. La marca `isLatest` se paga aparte del presupuesto de la marcha: una lectura exacta por nombre distinto devuelto en la página. Los cursores de corte pueden poner en el wire una identidad que la gramática de los nombres no admitiría: hoy es inalcanzable —los repositorios de los descriptores y del espejo están reservados, y solo la publicación y la sincronización escriben en ellos— y queda declarado como defensa en profundidad pendiente.
- **El cerramiento que mantiene la marcha sin pérdidas.** El almacén pagina por un índice que ordena las **claves escapadas**, no las identidades: un nombre con un carácter que el escape reescribe (`%`, `|`, `@` se escriben `%25`, `%7C`, `%40`, y los tres ordenan antes que las letras que un nombre admite) podría invertir los dos órdenes, y una página cuyo corte cayera entre ambos perdería filas que ninguna reparación puede devolver. En las superficies MCP eso es **inalcanzable por tres cerraduras convergentes**: la superficie raw tiene **reservados** los repositorios de los descriptores y del espejo (solo la publicación y la sincronización escriben en ellos); el nombre de un servidor se lee con una gramática que **no admite** ninguno de los caracteres que el escape reescribe (alfanuméricos, `.`, `-`, `_`); y la **versión no entra en la clave** — el escape solo reescribe el nombre, y las filas de un mismo nombre las ordena el propio puerto, como texto. El puerto genérico declara la precondición igualmente, para el llamador que algún día camine nombres fuera de esas cerraduras.

### Los errores de la lectura

Un servidor que no existe es un `404` con el detalle `Server not found`, como en el upstream: un cliente del contrato tiene que poder distinguir «no existe» de «no tiene versiones». El listado de **todos** los servidores no es un `404`: un registro sin servidores responde una página vacía. Y una versión que no existe es el mismo `404` con el mismo detalle, porque el upstream responde las dos cosas igual.

El listado puede responder además un `400` (un `limit`, un `cursor`, un `updated_since` o un `include_deleted` que no valen) y un `422` (una búsqueda de menos de tres caracteres, que el upstream también rechaza con un `422`).

La superficie de lectura contesta **siempre** en el dialecto del contrato: `application/problem+json` (RFC 9457), también cuando la petición está mal formada. Un camino que el enrutador no puede leer (un nombre que no es UTF-8) o una consulta con un parámetro repetido son un `400` **problem**, no un `400` en texto plano: la puerta del extractor está cerrada y la respuesta del registro es una sola forma. Lo mismo vale para la superficie de publicación: su `400` es siempre un `problem`, y el `400` del enrutador entra en el mismo dialecto.

### Lo que responde el enrutador, y no una operación

Un método que no es el de la ruta (un `POST` en `/v0.1/servers`, un `DELETE` en la versión de un servidor) responde `405 Method Not Allowed` **con el cuerpo vacío**. Ese `405` es una propiedad de la **ruta**, no de la operación: en el contrato el `operationId` es método más camino, y una ruta que no admite el método no es una operación que pueda fallar. Por eso no está en el catálogo de modos de fallo (que es un catálogo de lo que **estas operaciones** contestan) y no se declara como respuesta de ninguna de ellas en el OpenAPI. Es la respuesta del **enrutador**, y se declara aquí, que es donde se declaran las cosas que no son de una operación.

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
| `description` | valor controlado | La compone el registro a partir del nombre. El publicador no escribe prosa: si la envía tiene que ser exactamente la compuesta, y si la omite la compone el registro. Si el nombre es tan largo que la frase no cabe en los 100 caracteres que admite el contrato, el registro compone la frase con el nombre recortado (y con puntos suspensivos), de modo que un nombre válido nunca es un motivo para rechazar la publicación. |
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

**La lectura no es un subconjunto**: el listado, el detalle, las versiones, el cursor y los filtros hablan el dialecto v0.1, y un cliente escrito para el contrato encuentra aquí lo que espera. El listado se ordena como el del upstream (por nombre y por versión como texto, en ascendente), el detalle de las versiones se ordena por fecha de publicación de la más reciente a la más antigua, y la `latest` se elige con la regla del upstream (semántica contra semántica, la semántica contra la que no lo es, y la fecha cuando ninguna lo es).

**La publicación sí es un subconjunto**, y se declara: este registro no acepta `title`, `_meta`, `icons`, `repository`, las cabeceras, las variables, los argumentos ni la prosa de la descripción. Un cliente que reenvíe tal cual un `server.json` del contrato upstream con cualquiera de esas propiedades será rechazado con `422` y con el motivo en la respuesta.

## La superficie de publicación

La publicación es **administrativa**: cuelga de `/api/v1` (que es donde el servicio monta la API, y donde cuelgan las demás superficies administrativas del despliegue), la protege la autenticación y la autoriza Cedar, y el namespace del descriptor es el de la cuenta que publica. Las dos rutas las sirve el router y sus fallos declarados quedan atados al catálogo de modos de fallo del manejador por `tests/hsp372_mcp_registry.rs`; el documento modular que las describía se retiró con el resto del YAML legado (el historial de git lo conserva).

### El camino

```
PUT /api/v1/mcp/servers/{name}/versions/{version}
```

El `{name}` va con la barra codificada (`acme%2Fweather`), como en la superficie de lectura.

### Un ejemplo de petición

El cuerpo es el documento `server.json`. El perfil es cerrado, así que el documento lleva el nombre y la versión (que tienen que ser los del camino), la descripción que compone el registro (que **se puede omitir**, y si se envía tiene que ser exactamente la compuesta), la dirección del proyecto si la hay, y las ranuras de referencia:

```bash
curl -X PUT "http://127.0.0.1:3000/api/v1/mcp/servers/acme%2Fweather/versions/1.0.0" \
  -H "authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' \
  -d '{
        "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
        "name": "acme/weather",
        "version": "1.0.0",
        "packages": [{
          "registryType": "npm",
          "registryBaseUrl": "http://127.0.0.1:3000/npm/npm-hosted",
          "identifier": "weather-mcp",
          "version": "1.0.0",
          "fileSha256": "4f32757ac4e7d34334b50598a07e41bb5781bdefa41fcca1762407b3cfb00e1c",
          "transport": { "type": "stdio" }
        }]
      }'
```

La descripción se puede omitir porque la compone el registro: `MCP server acme/weather, published in this registry.`

### La respuesta

`201 Created` con el **documento que compone el registro** (nunca los bytes del publicador), su digest, el momento de la publicación y el veredicto sobre lo que el descriptor apunta:

```json
{
  "server": { "name": "acme/weather", "version": "1.0.0", "...": "..." },
  "digest": "4f32757ac4e7d34334b50598a07e41bb5781bdefa41fcca1762407b3cfb00e1c",
  "size_bytes": 243,
  "published_at": "2026-12-05T09:00:00Z",
  "resolution": {
    "packages": [{
      "registry_type": "npm",
      "identifier": "weather-mcp",
      "version": "1.0.0",
      "file_sha256": "4f32757ac4e7d34334b50598a07e41bb5781bdefa41fcca1762407b3cfb00e1c",
      "hosting": { "kind": "hosted", "repository": "npm-hosted", "digest": "4f32..." },
      "digest_verified": true
    }],
    "remotes": []
  }
}
```

### Los errores

| Estado | Cuándo | Qué dice |
| --- | --- | --- |
| `400` | El nombre del camino no es un nombre, la versión no es una versión, el cuerpo no es JSON, el nombre o la versión del documento no son los del camino, o el camino no se puede leer. | `detail` con el motivo. |
| `401` | La petición no lleva credencial. | **Texto plano** (`unauthorized`) y la cabecera `WWW-Authenticate: Bearer`: lo responde la **verja administrativa**, antes de que corra ningún manejador. |
| `403` | El permiso administrativo no está concedido (lo responde la **verja administrativa**), el namespace del descriptor no es el de la cuenta que publica, o el descriptor apunta a un paquete de este despliegue que la cuenta no puede leer (los dos últimos los responde el **registro**). | **Texto plano** en el primer caso; `detail` con el motivo en los otros dos. |
| `404` | La fila del repositorio del registro desaparece entre que se crea y que se publica: el catálogo contesta que no está. Es una **carrera**, y el contrato la cubre igualmente porque el código puede servirla. | `detail`. |
| `409` | Esa versión ya está publicada con **otro** documento. | `detail`: una versión publicada no se reescribe. |
| `422` | El documento no cabe en el perfil cerrado, no es un `server.json` del contrato, o un paquete que apunta no existe o su digest no es el que declara. | `detail` y `errors[]` con el problema de cada regla que lo rechazó. |
| `500` | La autorización no se pudo pedir. | **Texto plano** (`authorization unavailable`): lo responde la **verja administrativa**. |
| `503` | El catálogo o el almacén de contenido no están disponibles. | `detail`. |

Los rechazos del **registro** son `application/problem+json`: un `type`, un `title`, un `status`, un `detail` y, cuando el rechazo es sobre el documento, los `errors[]` (con `type`, `path`, `message`, `severity` y `reference`). Los rechazos de la **verja administrativa** son **texto plano**: la verja contesta antes de que corra ningún manejador y no habla el dialecto del contrato. Las dos formas quedan atadas al código: el catálogo de modos de fallo del manejador y `tests/hsp372_mcp_registry.rs` garantizan en ambas direcciones que lo que el código sirve es lo que está declarado.

### La lectura de resolución

```
GET /api/v1/mcp/servers/{name}/versions/{version}
```

Es la vista de Hodei de un descriptor: el documento que compone el registro, su digest y **el veredicto del registro sobre lo que el descriptor apunta**. Es la *evidencia de resolución* del AC#3, porque dice **dónde** están de verdad los paquetes: los que aloja este despliegue se nombran con el repositorio que los guarda y con su digest (`"hosting": {"kind": "hosted", ...}`) y con `digest_verified: true`, y los que viven en otro registro se dicen que viven en otro (`"kind": "external"`, `digest_verified: false`). Los remotos son direcciones HTTP que sirve otro: nunca son artefactos de este despliegue.

La versión `latest` de esta lectura es la que elige la regla del upstream, la misma que la superficie de lectura.

La resolución se **vuelve a calcular en cada lectura**, así que lo que era verdad al publicar puede dejar de serlo: si un paquete que aloja este despliegue ya no está, o su digest ya no es el que el descriptor declara, la lectura responde `422 Unprocessable Entity` (con `detail`), como la publicación. El `403` es para el descriptor que apunta a un paquete de este despliegue que la cuenta no puede leer, el `404` para el descriptor que no existe, y el `503` para el catálogo, el almacén de contenido o el autenticador que no están disponibles.

## Namespace

El namespace se deriva del `AccountId` respetando mayúsculas y minúsculas y sustituyendo cada `_` por `.`; los demás caracteres admitidos (los alfanuméricos y el guion) se conservan. Por ejemplo, `Acme`, `acme`, `acme_team` y `acme-team` producen respectivamente `Acme`, `acme`, `acme.team` y `acme-team`. La transformación es reversible porque `.` no es válido en un `AccountId`. Se admiten identificadores de hasta 128 caracteres, incluidos guiones bajos consecutivos (puntos consecutivos en el namespace).

El `AccountId` tiene que caber en esa gramática: el primer carácter alfanumérico y el resto alfanumérico, `_` o `-`. Una cuenta con otro carácter no tiene namespace propio, y su publicación se rechaza con un `403` en vez de publicar en el namespace de otro.

Esta regla cambió antes de que el registro publicara nada: no hay descriptores publicados con un namespace antiguo, no hay alias ni migración que hacer, y no debe asumirse compatibilidad de lectura o publicación para nombres de una normalización anterior.

## Resolución de los paquetes

Los descriptores se validan y pueden referenciar paquetes alojados en Hodei. Un paquete es **alojado** cuando su dirección base es la de este despliegue (la comparación es por origen, y no por ruta); entonces tiene que declarar la versión y el digest del fichero, se resuelve contra el artefacto existente y su digest se compara con el declarado: si no coincide, la publicación se rechaza con `422`. Una URL HTTP remota o una referencia a un paquete externo se mantiene explícitamente como externa, no se presenta como contenido alojado ni se copia al CAS.

## El espejo del registro oficial

El subregistro de arriba es un registro **privado**: lo que hay en él lo publica una persona de la cuenta. El **espejo** es otra cosa: replica los descriptores del **registro oficial** de MCP (`registry.modelcontextprotocol.io`) en el catálogo de la cuenta, de forma **paginada, idempotente y reanudable**, con **provenance** (de dónde vino cada descriptor) y **revisión** (quién lo aprobó).

El espejo **no es un proxy de sesión MCP**: no habla con un servidor MCP, no ejecuta sus herramientas y no lanza nada. **No descarga remotos**: sincroniza **documentos**, no binarios. Y **no acepta escrituras del cliente**: el cliente no publica en el espejo; publica en el subregistro privado, que es otra superficie.

### El upstream es una decisión del despliegue

El espejo lee **un upstream configurado**, declarado en la configuración del despliegue, y no una dirección que venga en un descriptor:

```toml
[mcp.mirror]
ttl_secs = 3600
max_pages = 10
page_limit = 30

[mcp.mirror.upstream]
id = "official-registry"
url = "https://registry.modelcontextprotocol.io"
scopes = ["v0.1/servers"]
```

El upstream se declara con la **misma forma** que declara un upstream de proxy (base, `scopes`, y opcionalmente una referencia de credencial), y eso es deliberado: el destino del espejo lo juzga la **misma política de egress** del despliegue que juzga el destino de un repositorio proxy, y las `scopes` dicen qué puede pedirse. Una dirección que venga dentro de un descriptor **nunca** decide adónde va el servicio: el espejo no la sigue, no la descarga y no la sirve. Un upstream fuera de la allowlist de egress se rechaza con `502` y el motivo dice que la política no lo permite.

Un despliegue que **no declara** upstream no espeja, y la superficie lo dice: el endpoint de sincronización contesta `503` y la capacidad de despliegue `mcp_mirror` vale `false` con el motivo `the MCP registry mirror is not configured in this deployment`.

### Las cuatro superficies

| Superficie | Camino | Qué hace |
| --- | --- | --- |
| Sincronización | `POST /api/v1/mcp/mirror/sync` | Lee el upstream página a página y guarda lo que encuentra. |
| Revisión | `PUT /api/v1/mcp/mirror/descriptors/{name}/versions/{version}` | Aprueba o revoca un descriptor ya sincronizado. |
| Listado | `GET /api/v1/mcp/mirror/servers` | Los descriptores **servibles** de la cuenta. |
| Detalle | `GET /api/v1/mcp/mirror/servers/{name}/versions/{version}` | Un descriptor y su procedencia. |

La sincronización y la revisión son **administrativas**: cuelgan de `/api/v1`, las protege la autenticación y las autoriza Cedar. El listado y el detalle son de lectura, y también los autoriza Cedar (sobre el repositorio del espejo de la cuenta): una cuenta no ve el espejo de otra.

### Sincronizar ≠ aprobar

Son dos decisiones distintas y el despliegue las toma en momentos distintos:

1. **Sincronizar** es una operación administrativa que copia el documento del fabricante **tal cual** y lo deja **pendiente de aprobación**. Lo sincronizado no se sirve: no aparece en el listado y no se descarga — tampoco por la superficie raw, que tiene el repositorio del espejo **reservado también de lectura**: un registro pendiente, una retirada que el upstream escondió o una copia caducada no se sirven por una puerta que no aplica la revisión.
2. **Aprobar** es la decisión de una persona, con su nombre y su instante, sobre un descriptor ya sincronizado. Lo aprobado se sirve; lo revocado deja de servirse.

El estado de un descriptor sincronizado tiene tres dimensiones, y ninguna sustituye a otra:

- **La del upstream** (`active`, `deprecated`, `deleted`), leída del `_meta` del propio upstream. Un descriptor `deleted` deja de servirse aunque esté aprobado: el fabricante lo retiró.
- **La de la revisión**: `pending`, `approved` o `revoked`, con quién y cuándo.
- **La de la frescura**: un descriptor aprobado tiene una **caducidad** (`ttl_secs`, una hora por defecto). Pasada la caducidad, deja de servirse **aunque** esté aprobado y el upstream lo siga publicando: la siguiente sincronización lo refresca.

La marca `isLatest` del upstream se copia como **provenance**, no como una regla: el espejo no recalcula la `latest`, la copia. El listado del upstream ordena por versión **como texto** (`1.10.0` antes que `1.2.0`) y su `isLatest` la decide por **precedencia semántica**: son dos reglas distintas, y el espejo las copia tal cual las ve. El contrato medido del upstream está en [`mcp-registry-upstream.md`](mcp-registry-upstream.md).

### Idempotencia y reanudación

- **Idempotente**: sincronizar dos veces lo mismo **no escribe nada** la segunda vez. El registro de cada descriptor se reescribe solo cuando cambia **su sustancia** o cuando **caduca**. Un documento cuyo digest cambia es un **conflicto**: el espejo no lo sobrescribe en silencio, porque un fabricante no debería cambiar lo que ya publicó bajo el mismo nombre y versión.
- **Reanudable**: la sincronización guarda el **cursor** del upstream y dos momentos distintos del upstream, y ninguno sustituye al otro. La **marca de agua confirmada** (`updated_since`) es el momento con el que la siguiente corrida filtra, y **solo avanza cuando la corrida termina**: una corrida interrumpida no deja el filtro por delante de lo que realmente se leyó. El **checkpoint** (`observed_since`) es el momento **más nuevo que cualquier corrida haya observado**, y ese se guarda aunque la corrida se corte a mitad: una corrida cortada ya vio momentos del upstream, y la que reanuda lee el **resto** del listado — las páginas de la cortada no se vuelven a leer — así que esos momentos solo sobreviven en el checkpoint. Si una corrida se corta, la siguiente **continúa** desde el cursor y, al terminar, deja confirmado el mayor momento **observado por cualquiera**, no solo el de las páginas que ella leyó.
- **Tres autoridades, y ninguna sustituye a otra**: la **aprobación** es la decisión local de una persona, y la sincronización no la toca; la **revisión del fabricante** es el `updatedAt` que el upstream declara en el `_meta` y el espejo **conserva** en la procedencia de cada registro — es la que decide qué lectura del upstream es la más nueva; y el **momento de lectura** (`retrieved_at`) es el reloj local de la corrida que construyó el registro, que no dice nada de lo fresca que era la respuesta que la produjo. Una lectura reciente de este despliegue no implica que la información recibida del upstream sea reciente: el upstream puede responder desde una réplica rezagada, y por eso la frescura la decide la revisión del fabricante y no el reloj.
- **Idempotente bajo concurrencia**: toda escritura del espejo — registro, revisión y estado — es **condicional**: lleva el digest de lo que leyó y el catálogo solo mueve el puntero si sigue apuntando exactamente ahí (la misma precondición optimista que usa la publicación). Si otra escritura movió el puntero en medio, el escritor **pierde la carrera**, relee lo que la otra dejó y decide de nuevo; tras varios intentos sin ganar, se retira con un `409` en vez de sobrescribir. De aquí salen las reglas que se sirven y se miden:
  - **La decisión más reciente manda.** Una sincronización que leyó una aprobación **antes** de que una revocación aterrice, no la resucita: su escritura condicional falla, relee el registro revocado y conserva esa decisión. La lectura posterior niega el descriptor. Y una revisión que compite con una sincronización que renovó la caducidad, releé y decide otra vez, sobre el registro como está ahora.
  - **La lectura con la revisión más vieja no se escribe.** Antes de escribir, la sincronización compara la **revisión del fabricante** que trae con la que el registro ya conserva: si la conservada es más nueva (la respuesta de esta corrida salió de una réplica rezagada), no degrada la procedencia ni los paquetes — la conserva entera (momento de lectura incluido) y solo renueva la validez. Un upstream que tocó un descriptor sin cambiar su contenido también deja la revisión nueva escrita: la sustancia del registro la incluye.
  - **El retiro no se enmascara bajo dos sincronizaciones cruzadas.** Cuando la escritura de una corrida pierde la carrera, el reintento adopta el registro que la otra dejó **entero** (procedencia y paquetes incluidos) **solo si su revisión del fabricante es más nueva**: si la ganadora vio el `deleted`, el retiro queda, aunque la perdedora construyera su registro **más tarde en el reloj local** — el intercalado medido es exactamente ese, la corrida que escribe la última leyó el upstream antes (una réplica rezagada respondió con `active`), y como la frescura la decide la revisión conservada y no el reloj, su página vieja no gana. La decisión de revisión la gana siempre la revisión.
  - **La marca de agua nunca retrocede.** Dos sincronizaciones que se cruzan sobre el mismo estado no se pisan: la corrida que llega tarde escribe solo si su puntero sigue intacto; si otra confirmó antes, sobrevive el estado que guarda la **mayor** marca de agua, el **mayor checkpoint** y el cursor limpio de la corrida que llegó al final — una corrida cortada a mitad no arrastra su cursor ni su filtro detrás, y su checkpoint tampoco se pierde. La siguiente corrida le pregunta al upstream con lo más nuevo que **ninguna** corrida haya visto, nunca con menos.
  - **La respuesta cuenta lo que quedó.** El informe de una sincronización dice el cursor, la marca de agua confirmada y el checkpoint del estado que **quedó persistido** tras su commit (el suyo si ganó, el del ganador si perdió): lo que observó (`observed_watermark`) y lo que quedó confirmado (`watermark`) se cuentan por separado. Y una decisión de revisión que no llegó a aterrizar deja su **traza** en el registro de auditoría, negada, como deja la suya una sincronización que falla.

### Lo que se guarda, y dónde

El espejo guarda, en el **repositorio raw de la cuenta** (`mcp-mirror`, una clave reservada como la del registro: la superficie raw la rechaza al leer, al escribir y al borrar, con un `403`):

- `descriptors/{namespace}/{nombre}/{version}.json` — el **documento del fabricante, verbatim**. Su digest es el del fabricante.
- `records/{namespace}/{nombre}/{version}.json` — el **registro**: la procedencia, el estado del upstream, la revisión, los enlaces de los paquetes y su estado.
- `state.json` — el cursor, la marca de agua confirmada, el checkpoint (el mayor momento observado) y el informe de la última corrida.

En el catálogo, cada pieza vive bajo **sus propias coordenadas de versión**, y la regla del almacén real manda: una fila de versión por coordenadas, y coordenadas que ya están con otro contenido son un `409`. Por eso:

- el **documento del fabricante** va bajo las **coordenadas del descriptor** (`nombre` en `version`): es inmutable — el espejo se niega a reescribirlo si el fabricante cambia lo publicado — y esa fila es precisamente su inmutabilidad, escrita;
- el **registro** y el **estado** son **mutables** (la procedencia se mueve con cada corrida, la revisión cambia el registro, el cursor mueve el estado), y contenido mutable bajo coordenadas inmutables no vale: van bajo **coordenadas compañeras dirigidas por su contenido** (`nombre#record` y `upstream#state`, con la versión siendo el digest de la propia pieza), la misma forma que usa el packument de npm. La ruta es el puntero que se mueve; la fila de versión de cada contenido no se reescribe jamás.

El aislamiento de cuenta sale de aquí: cada cuenta tiene su propio repositorio, y el `mcp-mirror` de una cuenta no es el de otra.

### Los paquetes: cuatro estados, y ninguno es una promesa

El espejo sincroniza **documentos**. Cada paquete que un descriptor apunta queda en uno de cuatro estados, y el estado dice **qué puede hacer este despliegue con ese paquete**, no qué hizo el fabricante:

| Estado | Qué significa |
| --- | --- |
| `hosted` | El paquete está **alojado** en este despliegue: se da su repositorio y su digest. |
| `mirrorable` | Se puede pedir por el **espejo de proxy** de la cuenta para ese ecosistema: se da el repositorio proxy, su formato y la ruta del paquete. El espejo no lo descarga: lo descarga quien lo pida, con la política de egress del despliegue. |
| `not_vendored` | El paquete apunta a un registro que **no es este**: la referencia se anota y no se promete nada. |
| `not_ready_offline` | El paquete se pediría por el espejo de proxy, pero el despliegue **no alcanza** el upstream ahora: el descriptor está, los bytes no. |

Un paquete externo **no se descarga jamás** por el hecho de estar sincronizado, y el despliegue no lo sustituye: el fabricante es el fabricante.

### Lo que el espejo **no** hace

- **No es un proxy de sesión MCP.** No habla el dialecto de una sesión, no invoca herramientas y no arranca servidores.
- **No descarga remotos.** La sincronización lee **documentos**; los bytes de los paquetes se piden al mirror de proxy cuando alguien los pide, y por la ruta normal de ese mirror.
- **No ejecuta ninguna instrucción.** El documento del fabricante se guarda **verbatim**; nada de lo que dice se interpreta, se evalúa ni se ejecuta. Un `server.json` es un documento de descubrimiento, no un programa.
- **No acepta escrituras del cliente.** El cliente no publica en el espejo (publica en el subregistro privado); el espejo solo se escribe por la sincronización y por la revisión. Y **no se lee por una puerta lateral**: la superficie raw tiene el repositorio del espejo reservado para leer, escribir y borrar — la única lectura del espejo es la suya, que aplica la aprobación, esconde lo retirado y caduca las copias vencidas.

### Los límites del espejo, declarados

- El espejo guarda el **documento del fabricante verbatim**, y eso tiene una consecuencia que hay que decir: la garantía del subregistro privado de que «aquí no hay texto libre donde esconder una credencial» es **estructural** (su perfil es cerrado y no tiene ranuras libres) y **no se extiende al espejo**. El documento del fabricante se guarda como es, con sus campos, porque un espejo que reescribe el documento del fabricante deja de ser un espejo. Quien use el espejo tiene que tratar el documento del fabricante como lo que es: **texto del fabricante**, no contenido validado por este despliegue.
- La **procedencia** dice de dónde vino el descriptor (upstream, base, estado, `publishedAt`, `updatedAt`, `isLatest`) y **no** dice que el contenido sea benigno. Hodei no audita el contenido del fabricante.
- El **TTL** es una caducidad de servicio, no una promesa de frescura: entre dos sincronizaciones, un descriptor aprobado puede caducar y dejar de servirse.
- El **listado del espejo se pagina por identidad** (`limit` más `cursor`, con `nextCursor` en el metadata): pedir 20 resultados ya no procesa el espejo entero — la marcha pide al catálogo lo que la página necesita, y la decisión de Cedar y el filtro de cuenta ocurren **antes** de leer y dentro de la consulta. Un registro no aprobado, retirado o vencido no se sirve, y su identidad no se filtra por el cursor: no existe para la página.
- El upstream **no se declara en el código**: va en la configuración, con sus `scopes`, y lo juzga la allowlist de egress. Un despliegue con la allowlist cerrada no puede espejar el registro oficial, y su `mcp_mirror` lo dice.
- La **credencial** del upstream, si el upstream la pide, se referencia por nombre (`credential_ref`) y la resuelve el despliegue; no se escribe en el catálogo ni en el documento que se sincroniza.
- El espejo **no se ha ejercitado contra el registro oficial en vivo**: el upstream de las pruebas es un fixture en proceso que habla el dialecto que **sí** se midió en vivo (la medida está en [`mcp-registry-upstream.md`](mcp-registry-upstream.md) y su evidencia en [`mcp-registry-upstream-hsp380.txt`](../../evidence/mcp-registry-upstream-hsp380.txt)). La **descarga de un paquete del upstream oficial tampoco está acreditada**: lo que se acredita es que el paquete alojado en Hodei se descarga y que el externo no se descarga nunca.
- La suite proporcional (`tests/hsp380_mcp_mirror.rs`) mide el espejo contra un **catálogo en memoria**: es la que dice lo que el espejo **hace**. La que dice que lo que hace **sobrevive al grafo real** es [`tests/hsp380_mcp_mirror_it.rs`](../../tests/hsp380_mcp_mirror_it.rs), el target `*_it` del espejo: el **binario real** sobre un **Dgraph real**, con el upstream en proceso, y el recorrido mínimo completo — sincronizar (`created == N`), **volver a sincronizar sin escribir nada** (la idempotencia sobre el grafo, que es lo que el catálogo en memoria no puede ver: una fila de versión por coordenadas y un `409` cuando el contenido cambia bajo coordenadas que ya están), aprobar, listar lo aprobado, y una corrida cortada por `max_pages` que **continúa donde paró**. Sin alpha se salta a sí mismo y el gate declara `NOT_RUN`, como los demás `*_it`. Su salida está en [`mcp-mirror-hsp380.txt`](../../evidence/mcp-mirror-hsp380.txt).

## El grupo de los catálogos

El subregistro privado y el espejo son **dos catálogos** de la misma cuenta. El **grupo de los catálogos** es la vista que los lee como uno: un cliente consulta el grupo y ve la unión de los dos, con **precedencia determinista**, **autorización** aplicada e **identidad estable** — el descriptor que vuelve dice de qué catálogo vino.

El grupo **no es otro servicio de descubrimiento** y **no es un formato de repositorio nuevo**: es la **misma superficie MCP** del contrato v0.1, leída a través de un catálogo compuesto. No hay ninguna operación nueva: el parámetro de consulta `catalog` nombra el grupo en las cuatro lecturas que ya existían (el listado del contrato, las versiones de un servidor, una versión y la vista de Hodei). Sin el parámetro, la lectura es exactamente la de siempre.

### Cómo se declara

El grupo es un **repositorio de la cuenta**: uno en formato `raw` y modalidad `group`, cuyos miembros son los catálogos, **en el orden de la precedencia**. Se declara como cualquier repositorio de grupo:

```bash
curl -X POST /api/v1/catalog/repositories \
  -H "Authorization: Bearer $TOKEN" \
  -d '{
    "name": "mcp-group",
    "format": "raw",
    "mode": "group",
    "settings": { "group": { "members": ["mcp-registry", "mcp-mirror"] } }
  }'
```

El **orden de los miembros es la precedencia**: para unas coordenadas (nombre y versión), el primer miembro que las tiene es el que el grupo sirve. No hay votación ni «el más reciente»: dos lecturas con la misma configuración dan el mismo origen.

### Las reglas de la lectura

- **Identidad estable.** Cada descriptor de la respuesta lleva su `origin` (`private`, o `mirrored` con el `upstream_id` del que el espejo leyó la copia). La identidad de un descriptor del grupo es su nombre, su versión **y su origen**: dos registros con el mismo nombre y versión en catálogos distintos son dos registros.
- **Aislamiento.** Un miembro que quien pregunta no puede leer se **omite del recorrido sin decir si existe**: sus nombres no aparecen en el listado, ni siquiera como colisión identificada (nombrarla diría que el miembro está). El grupo además **no concede nada** que el camino directo no conceda: Cedar decide sobre el grupo y sobre cada miembro, igual que en los grupos de los formatos binarios.
- **La colisión se identifica, no se disuelve.** Si el privado y el espejo tienen el mismo nombre y versión con **contenido distinto**, el grupo sirve el que la precedencia elige y **lo dice**: la respuesta lleva `collision`, con el origen servido y los orígenes que quedaron fuera. El mismo documento en los dos catálogos (el mismo digest) **no** es una colisión: es un descriptor visto dos veces.
- **No se mezclan transportes.** El documento servido es el del ganador, **verbatim**, y los paquetes que lleva son los del ganador, con sus transportes. Un descriptor cuyo paquete es npm nunca se combina con otro cuyo paquete es OCI.
- **El paquete se resuelve desde Hodei cuando está alojado.** La vista de Hodei de un descriptor del grupo (el mismo `GET /api/v1/mcp/servers/{name}/versions/{version}`, con `catalog`) lleva la resolución de siempre: el paquete alojado aquí se nombra con su repositorio y su digest verificado; y un descriptor que viene del espejo conserva además su **revisión** (la aprobación de la copia) y sus **referencias** (el estado de cada paquete: `hosted`, `mirrorable`, `not_vendored`, `not_ready_offline`).
- **El grupo no publica nada.** Ni `PUT`, ni sincronización, ni escritura de ningún tipo: el grupo es una lectura, y los únicos escritores de los catálogos siguen siendo la publicación (en el privado) y la sincronización (en el espejo). La superficie raw ya rechaza las escrituras en cualquier repositorio de grupo, y este no es una excepción.
- **Paginación determinista.** El listado del grupo se ordena como el contrato ordena el suyo (por nombre, y luego por versión como texto) y se pagina con el mismo cursor: la misma consulta devuelve la misma página, y el cursor recorre la unión sin repeticiones.

### Lo que el grupo no es

- **No es un formato nuevo.** En la matriz de capacidades no hay ninguna celda nueva: los catálogos MCP son un **perfil** (el tipo catálogo), y el grupo es una propiedad de lectura de ese perfil, no un formato de repositorio que se pueda crear. La UI que lee la matriz no cuenta el grupo como repositorio binario nuevo.
- **No es un servicio de descubrimiento duplicado.** Es la misma superficie del contrato, con el mismo dialecto y los mismos modos de fallo declarados; el grupo no añade ningún modo de fallo nuevo.
- **No es un mirror de segundo orden ni un agregador materializado.** El grupo no guarda nada y no sincroniza nada: es una lista ordenada de catálogos y una regla de lectura, y cada lectura la recalcula.

### Los límites del grupo, declarados

- La composición es de los **descriptores servibles**: un registro del espejo que no está aprobado, que el upstream retiró o que caducó, no está en el grupo, igual que no está en el listado del espejo.
- Los miembros que no son los catálogos MCP (cualquier otro repositorio raw del grupo) **no aportan nada**: solo contribuyen los ficheros que una superficie que compone descriptores escribió, porque la lectura exige la marca de las coordenadas del descriptor, y la superficie raw no la pone nunca.
- La **colisión se sirve por precedencia**, no por contenido: el grupo no compara la «calidad» de los dos documentos ni pregunta al upstream. Quien declara el grupo decide el orden, y el orden decide.
- El grupo no tiene target `*_it` propio: se mide en la suite en memoria (`tests/hsp383_mcp_group.rs`) sobre los mismos seams que los grupos de los formatos binarios ya ejercitan sobre el grafo real. Su salida está en [`evidence/mcp-group-hsp383.txt`](../../evidence/mcp-group-hsp383.txt).

## Límites

- La compatibilidad comprobada es de protocolo con MCP Registry v0.1. No se afirma integración nativa con el SDK/cliente oficial ni autenticación de publishers oficiales: la capacidad se declara `protocol_only` y `accredited_with_native_client` es `false`.
- Hodei descubre descriptores; no ejecuta herramientas ni servidores MCP y no almacena credenciales de estos.
- La garantía de que este registro no guarda credenciales es **estructural**: no hay ninguna ranura donde escribir texto libre, y lo que se almacena es el documento que compone el registro. No es una promesa absoluta frente a un secreto escondido en un nombre o en una ruta: es la limitación de toda lista blanca por ranura.
- `include_deleted` es un no-op declarado: el registro no borra y la bandera no cambia la respuesta.
- Se referencian los formatos de paquete ya existentes. Este subregistro no crea un formato de repositorio ni otro formato de paquete.
- Cargo y NuGet alojados se verifican contra el repositorio y la ruta de descarga indicados; las referencias locales a repositorios proxy o de grupo se rechazan explícitamente porque su resolución gobernada todavía no está verificada por este registro. El schema fijado permite `cargo` como cadena de `registryType`, aunque no lo enumere entre sus ejemplos.
- Las referencias MCPB locales a Raw se rechazan con `422`: Raw registra el digest como versión de catálogo y no aporta una asociación confiable entre la versión MCPB declarada y el artefacto. Comprobar la ruta y el digest no demuestra esa asociación, que tampoco puede inferirse de la ruta sin un contrato adicional. Esta restricción es un bloqueo de la funcionalidad MCPB alojada, no su implementación; las referencias MCPB externas siguen siendo externas y no verificadas.
- Un paquete OCI de este registro nombra el **repositorio de la cuenta que guarda la imagen**, con la gramática de las claves de repositorio, y se resuelve contra el manifiesto que ese repositorio sirve: la dirección base tiene que ser la raíz de la superficie OCI de este despliegue (`/` o `/v2`) y el digest es el del manifiesto del catálogo. En esta tarea el cliente de OCI no se ha ejercitado como cliente nativo: la evidencia de AC3 es de npm.
- El **espejo** (sección anterior) tiene sus propios límites, y son distintos de los del subregistro: guarda el documento del fabricante **verbatim**, así que la garantía de que «aquí no hay texto libre donde esconder una credencial» **no se extiende al espejo**; sincroniza **documentos**, no binarios; y no acepta escrituras ni lecturas del cliente por la superficie raw, que tiene el repositorio del espejo reservado por completo. El espejo tampoco se ha ejercitado contra el **registro oficial en vivo**: el upstream de las pruebas es un fixture en proceso que habla el dialecto medido (el contrato medido está en [`mcp-registry-upstream.md`](mcp-registry-upstream.md)), y la descarga real de un paquete del upstream oficial **no** está acreditada.
- El **grupo de los catálogos** (sección anterior) es una vista de lectura y hereda los límites de sus miembros: sirve el documento del fabricante tal cual cuando gana el espejo, sirve el documento compuesto cuando gana el privado, y **no valida nada de lo que sirve** más allá de lo que sus catálogos ya validaron al escribirlo. La colisión que identifica es información de servicio (qué origen ganó y cuál quedó fuera), no un veredicto sobre qué contenido es el bueno.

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

El **espejo** tiene su propio recorrido real: [`tests/hsp380_mcp_mirror_it.rs`](../../tests/hsp380_mcp_mirror_it.rs) levanta el **binario real** sobre un **Dgraph real** con el upstream en proceso, sincroniza dos veces (la segunda no escribe nada), aprueba, lista lo aprobado, comprueba que la superficie raw se niega a servir lo pendiente, y reanuda una corrida cortada por `max_pages`. Es un target `*_it`: sin `HODEI_GRAPH_IT_ENDPOINT` se salta a sí mismo y el gate del pipeline declara `NOT_RUN`.

`tests/hsp372_mcp_consumer_it.rs` es la prueba que monta el recorrido entero: levanta el **binario real** sobre un **Dgraph real**, publica el paquete con el **cliente npm real**, publica el descriptor por HTTP (con Cedar real) y ejecuta el consumidor de arriba. Es un target `*_it`: sin `HODEI_GRAPH_IT_ENDPOINT` se salta a sí mismo (el gate del pipeline declara `NOT_RUN`), y sin `node` o `npm` **falla**, porque un cliente que no está nunca es un verde.

```bash
HODEI_GRAPH_IT_ENDPOINT=127.0.0.1:19391 \
HODEI_GRAPH_IT_USER=groot \
HODEI_GRAPH_IT_PASSWORD=password \
HODEI_GRAPH_IT_ADMIN=127.0.0.1:19390 \
HODEI_REQUIRE_IT=1 CARGO_TARGET_DIR=$PWD/target \
cargo test --test hsp372_mcp_consumer_it -- --test-threads=1 --nocapture
```

Los puertos son los del alpha de la corrida que está en la evidencia; sin `HODEI_GRAPH_IT_ENDPOINT` la prueba se salta a sí misma, y con `HODEI_REQUIRE_IT=1` ese salto es un fallo en vez de un verde.

La salida de la última ejecución real está en [`evidence/mcp-registry-consumer-hsp372.txt`](../../evidence/mcp-registry-consumer-hsp372.txt), con el comando, las versiones y el hash que se comprobó.

La cobertura automatizada de publicación autenticada, namespace/permisos, validación (con credencial y sin credencial), paginación, distinción entre referencias externas y artefactos alojados, no-persistencia del perfil cerrado, inmutabilidad del descriptor y el instante que ordena las versiones, comprobación del almacén de contenido contra un almacén que ya tiene bytes, rechazo de lo que escribe otra superficie, y descubrimiento/obtención de un paquete npm por un consumidor de protocolo está en `tests/hsp372_mcp_registry.rs`.

El rechazo del namespace de otra cuenta se mide con un principal que tiene **todos** los permisos que pide la publicación: un `403` que depende de que al principal le falte un permiso no demuestra nada. Lo mismo vale para la reserva de la clave del registro de descriptores en la superficie raw, que se mide con un principal que puede escribir en cualquier repositorio y con el control de que la misma ruta se publica en otro repositorio.
