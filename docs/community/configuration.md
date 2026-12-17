# Referencia de configuración

Esta página es la **referencia** (en el sentido de Diátaxis) de la
configuración declarativa de `hodei-artifacts-api`: cada clave del
perfil productivo [`config/dgraph.toml`](../../config/dgraph.toml) (secciones 3
y 4), las variables de entorno y la diferencia entre un laboratorio y una
producción. La fuente de
verdad es [`src/config.rs`](../../src/config.rs); si algo de aquí discrepa del
código, manda el código.

> **Cómo se verificó.** Los comportamientos marcados como *(verificado)* se
> ejecutaron con el binario `hodei-artifacts-api`
> compilado de este repositorio, sobre directorios temporales. El resto está
> citado de `src/config.rs`.

## 1. Cómo se carga la configuración

El servicio lee su configuración **relativa al directorio de trabajo**, de
menor a mayor precedencia:

| Orden | Fuente | Nota |
| --- | --- | --- |
| 1 (menor) | `config/default.toml` | La distribución lo trae; sin él el servicio no arranca (*verificado*: `missing field \`server\``). |
| 2 | `config/{RUN_MODE}.toml` | `RUN_MODE` vale `development` si no se define. La imagen OCI fija `RUN_MODE=dgraph` (el perfil de grafo, HSP-314 F2). |
| 3 | `config/local.toml` | Ajustes locales; no se versiona. |
| 4 (mayor) | Variables `HODEI_<SECCIÓN>__<CLAVE>` | Ganan siempre. |

La carga es **estricta**: una clave obligatoria ausente o un valor inválido
detiene el arranque con un mensaje que nombra la clave y la variable que la
arregla (*verificado*, por ejemplo `Invalid log level 'loud'. Valid values:
trace, debug, info, warn, error`).

Cuando se usa `RUN_MODE=dgraph`, el fichero de perfil se **superpone** a
`config/default.toml`: lo que el perfil no dice lo aporta el `default.toml`.
El único perfil es el de grafo; un despliegue sin sección `[graph]` se rechaza
con `GRAPH_PROFILE_REQUIRED` (sección 4).

## 2. Variables de entorno

### 2.1 La regla `HODEI_<SECCIÓN>__<CLAVE>`

- Prefijo `HODEI_`, y **doble guion bajo** (`__`) entre sección y clave, y
  entre tablas anidadas.
- Los valores se interpretan como número o booleano cuando lo son.
- Las claves de tipo lista se escriben **separadas por comas**. Solo estas
  cinco se interpretan como lista:
  `security.cors_allowed_origins`, `proxy.allowed_hosts`,
  `proxy.allowed_credentials`, `public_url.trusted_proxies` y
  `mcp.mirror.upstream.scopes`.

```bash
HODEI_SERVER__PORT=8080
HODEI_GRAPH__ENDPOINT=dgraph-alpha:9080          # clave de [graph]
HODEI_CONTENT__S3__BUCKET=hodei-content          # tabla anidada [content.s3]
HODEI_SECURITY__CORS_ALLOWED_ORIGINS=https://app.example,https://admin.example
```

Una variable con el prefijo mal escrito se **descarta sin error**: comprueba
siempre en el log de arranque que el valor llegó (el servicio imprime
`Server:` y `Schema storage:`).

### 2.2 Variables que no siguen la regla

| Variable | Quién la lee | Efecto |
| --- | --- | --- |
| `RUN_MODE` | `src/config.rs`, `src/main.rs` | Elige `config/{RUN_MODE}.toml`. Por defecto `development`. |
| `HODEI_METADATA_SIGNER_ARMOR` | `src/openpgp.rs` | Clave secreta OpenPGP blindada con la que el hub firma los metadatos de APT y RPM. Si falta, el arranque genera una clave **efímera** distinta en cada arranque. Si no es una clave secreta blindada, el proceso aborta con `HODEI_METADATA_SIGNER_ARMOR must hold an armored OpenPGP secret key` (*verificado*). Ver [`operations.md`](operations.md). |
| `RUST_LOG` | `src/main.rs` | Si está definida, tiene prioridad sobre `logging.level` para el filtrado de trazas. |
| Variable nombrada en `credential_ref = "env:NOMBRE"` | `src/proxy/fetch.rs` | Credencial de un upstream de proxy. Solo se lee si `NOMBRE` está en `proxy.allowed_credentials`. |
| Credenciales de S3 | SDK de AWS | No hay clave de credencial en el TOML: salen de la cadena estándar del SDK (entorno, configuración compartida, rol de identidad). |

## 3. Claves comunes del perfil de grafo

Claves de `config/default.toml` y `config/dgraph.toml` que no son de `[graph]`.
El perfil productivo declara `content.backend = "s3"`; `server.*`
y `server.max_body_size` toman los valores de `dgraph.toml` (`0.0.0.0`, 50 MiB).
Los valores de la tabla son los de `default.toml`.

| Clave | Valor en el perfil | Variable de entorno | Qué hace |
| --- | --- | --- | --- |
| `server.host` | `"0.0.0.0"` | `HODEI_SERVER__HOST` | Dirección de escucha. No puede estar vacía. |
| `server.port` | `3000` | `HODEI_SERVER__PORT` | Puerto, 1-65535 (0 se rechaza). |
| `server.request_timeout_secs` | `30` | `HODEI_SERVER__REQUEST_TIMEOUT_SECS` | Tiempo máximo de una petición; debe ser mayor que 0. |
| `server.max_body_size` | `10485760` | `HODEI_SERVER__MAX_BODY_SIZE` | Tamaño máximo del cuerpo, en bytes (10 MiB); mayor que 0. |
| `database.namespace` | `"hodei"` | `HODEI_DATABASE__NAMESPACE` | No puede estar vacío. |
| `database.database` | `"artifacts"` | `HODEI_DATABASE__DATABASE` | No puede estar vacío. |
| `database.pool_size` | `10` | `HODEI_DATABASE__POOL_SIZE` | Mayor que 0. |
| `schema.register_iam_on_startup` | `false` | `HODEI_SCHEMA__REGISTER_IAM_ON_STARTUP` | Registra el esquema IAM al arrancar. |
| `schema.validate` | `true` | `HODEI_SCHEMA__VALIDATE` | Valida los esquemas tras construirlos. |
| `security.admin_api_enabled` | `false` | `HODEI_SECURITY__ADMIN_API_ENABLED` | Abre `/api/v1`; con `false` toda ruta administrativa responde `403`. Abrirla exige además autenticador y autorizador. |
| `security.raw_api_enabled` | `false` | `HODEI_SECURITY__RAW_API_ENABLED` | Superficie de contenido crudo (`/repository/...`). |
| `security.cors_allowed_origins` | `[]` | `HODEI_SECURITY__CORS_ALLOWED_ORIGINS` | Vacío = sin acceso entre orígenes. Se rechaza `*`, mayúsculas, fragmentos y puertos por defecto (`:80`, `:443`). |
| `logging.level` | `"info"` | `HODEI_LOGGING__LEVEL` | `trace`, `debug`, `info`, `warn` o `error`. |
| `logging.format` | `"json"` | `HODEI_LOGGING__FORMAT` | `pretty`, `json` o `compact`. |
| `logging.include_timestamps` | `true` | `HODEI_LOGGING__INCLUDE_TIMESTAMPS` | Marca de tiempo en cada traza. |
| `logging.include_location` | `false` | `HODEI_LOGGING__INCLUDE_LOCATION` | Fichero y línea en cada traza. |
| `repository.durable` | `true` | `HODEI_REPOSITORY__DURABLE` | Usa el adaptador durable en lugar del de memoria. |
| `content.cas_path` | `"/app/data/hodei.cas"` | `HODEI_CONTENT__CAS_PATH` | Directorio del almacén por digest. Debe ser escribible (el arranque lo comprueba). |
| `content.verified_spool_path` | `./data/hodei.verified-spool` | `HODEI_CONTENT__VERIFIED_SPOOL_PATH` | Directorio del *spool* privado de la lectura verificada (HSP-422, LSR-01): todo contenido por encima de 1 MiB se verifica y sirve desde un fichero privado aquí. Debe ser un disco **efímero y escribible propio** (un `emptyDir` con `sizeLimit` en Kubernetes); el arranque lo comprueba y detiene el servicio si no puede escribirlo, porque sin él no hay descargas por encima de 1 MiB. Jamás deriva del CAS ni retrocede a él. |
| `content.staging_max_age_secs` | `3600` | `HODEI_CONTENT__STAGING_MAX_AGE_SECS` | Edad a partir de la cual se limpia una subida interrumpida. Mínimo 60. |
| `content.backend` | `"filesystem"` | `HODEI_CONTENT__BACKEND` | `filesystem` o `s3`. No hay *fallback* entre ambos. |

`content.cas_path` solo se usa con `content.backend = "filesystem"`; con `s3`
no se escribe ningún byte en él.

## 4. Backend de contenido S3 y perfil de grafo

`RUN_MODE=dgraph` declara los metadatos en un Alpha de Dgraph y el contenido en
un almacén compatible con S3. Las claves que lo distinguen del resto de la
sección 3:

| Clave | Valor en el perfil | Variable de entorno | Qué hace |
| --- | --- | --- | --- |
| `database.db_type` | `"dgraph"` | `HODEI_DATABASE__DB_TYPE` | Declara el backend Dgraph. |
| `schema.storage_type` | `"dgraph"` | `HODEI_SCHEMA__STORAGE_TYPE` | Almacén de esquemas en Dgraph. |
| `content.backend` | `"s3"` | `HODEI_CONTENT__BACKEND` | Contenido en un almacén de objetos. Exige la tabla `[content.s3]`. |
| `content.s3.bucket` | `"hodei-content"` | `HODEI_CONTENT__S3__BUCKET` | Obligatoria; no puede estar vacía. |
| `content.s3.endpoint` | `"127.0.0.1:4566"` | `HODEI_CONTENT__S3__ENDPOINT` | Endpoint propio, para almacenes compatibles con S3 que no son AWS. Por defecto, el de AWS para la región. |
| `content.s3.region` | `"eu-west-1"` | `HODEI_CONTENT__S3__REGION` | Región del *bucket*. Por defecto la resuelve el SDK. |
| `content.s3.tls` | `false` | `HODEI_CONTENT__S3__TLS` | Habla TLS con el endpoint. Por defecto `true`. |
| `content.s3.profile` | — | `HODEI_CONTENT__S3__PROFILE` | Familia del backend (`aws`, `garage`, `rustfs`, `seaweedfs`, `ceph`, `localstack`, `unknown`). Selecciona la matriz declarada de capacidades; ausente o `unknown` = camino conservador (nada no acreditado se envía). Un nombre fuera del conjunto se rechaza. |
| `content.s3.part_size` | ausente (8 MiB del almacén) | `HODEI_CONTENT__S3__PART_SIZE` | Tamaño de la parte de la subida multipart, en bytes. La memoria en vuelo de una sesión queda acotada por `part_size * max_inflight_parts`, y las partes pendientes más la que se está construyendo dibujan la clase `multipart` del presupuesto conjunto. No puede bajar del mínimo que S3 acepta para toda parte que no sea la última: 5 MiB (5242880). |
| `content.s3.max_inflight_parts` | ausente (4 del almacén) | `HODEI_CONTENT__S3__MAX_INFLIGHT_PARTS` | Partes que una sesión de escritura permite en vuelo antes de esperar. `0` se rechaza: una sesión que no puede sostener ninguna parte no puede escribir nunca. |
| `content.s3.small_object_threshold` | ausente (1 MiB del almacén) | `HODEI_CONTENT__S3__SMALL_OBJECT_THRESHOLD` | Umbral del objeto pequeño (HSP-412), en bytes: el contenido de hasta este tamaño se publica con UNA escritura condicional sobre la clave CAS y no crea ningún *multipart upload* — el contenido vacío incluido. Vive bajo el presupuesto: la sesión pequeña deja sus bytes en la misma reserva que toda sesión sostiene (`part_size`), y un umbral por encima se rechaza en la configuración y en el almacén. |

### Estado: el único perfil es el de grafo

Los perfiles `standalone` (RocksDB embebido) y `external` ya no existen: se
retiraron con el motor embebido (HSP-314 F4) y `config/` solo trae
`default.toml`, `dgraph.toml` y `release.toml`. La autoridad de metadatos es la
sección `[graph]` de `config/dgraph.toml` (siguiente apartado), no
`database.db_type`. Los valores `endpoint = "127.0.0.1:4566"` y `tls = false`
de la tabla son los de un almacén local de pruebas, no los de producción
(sección 6).

### Perfil `dgraph.toml`

[`config/dgraph.toml`](../../config/dgraph.toml) es el perfil productivo sobre
la autoridad única del grafo. Se carga con `RUN_MODE=dgraph` y, como el resto
de perfiles, se superpone a `config/default.toml`. Viaja en la imagen OCI junto
con los demás ficheros de `config/` (la imagen copia el directorio entero),
y la imagen fija `RUN_MODE=dgraph` por defecto (HSP-314 F2): sin Alpha, sin
credenciales y sin almacén de objetos accesibles, el arranque falla cerrado.

> **Superficies cerradas hasta F3.** La investigación no tiene cableado sobre
> Dgraph todavía (HSP-314 F3) y sigue cerrada en este perfil. Los hechos de
> riesgo y el reactor de CVE (`POST /api/v1/advisories/accept`) sí corren sobre
> Dgraph (HSP-314 F3a y F3b-3).

Lo que el perfil declara:

- `[graph]` con `endpoint` (`host:port` del Alpha), `namespace`, la tabla
  `[graph.tls]` (`enabled`, `ca_cert_path`, `server_name`) y
  `[graph.credentials]` con `userid`. La contraseña no va en el fichero: se
  inyecta con `HODEI_GRAPH__CREDENTIALS__PASSWORD`.
- `[database] db_type = "dgraph"`, que declara el grafo (cualquier otro valor
  se rechaza).
- `[content] backend = "s3"` con su tabla `[content.s3]`: los bytes no viven
  en el grafo.

El significado de cada clave de `[graph]` está en la sección 5.8. Una clave
desconocida bajo `[graph]`, `[graph.tls]` o `[graph.credentials]` se
**rechaza** con un error que nombra la clave; en particular, `namespace` va en
`[graph]`, antes de las subtablas, y bajo `[graph.credentials]` detiene el
arranque en lugar de ignorarse.

## 5. Claves que los perfiles no declaran

Tienen valor por defecto y se pueden añadir a cualquier fichero de perfil o
fijar con variable de entorno.

### Importación desde Nexus y Artifactory

La sección `[migration_import]` limita cada solicitud de inventario o importación. Sus valores predeterminados son `max_inventory_bytes = 67108864`, `max_items = 50000`, `max_search_pages = 1000`, `max_import_bytes = 1073741824`, `overall_timeout_secs = 300` y `max_redirects = 5`. El operador puede elevarlos o reducirlos, por ejemplo con `HODEI_MIGRATION_IMPORT__MAX_IMPORT_BYTES=2147483648`. Los límites de bytes, elementos, páginas y tiempo deben ser positivos; los campos desconocidos se rechazan. El límite por artefacto también está sujeto a `server.max_body_size` y `proxy.max_bytes`; el plazo HTTP general del servidor puede ser más corto.

| Clave | Por defecto | Qué hace |
| --- | --- | --- |
| `migration_import.max_inventory_bytes` | `67108864` | Bytes totales de las respuestas de inventario a lo largo de la solicitud. |
| `migration_import.max_items` | `50000` | Máximo de elementos del inventario. |
| `migration_import.max_search_pages` | `1000` | Máximo de páginas de búsqueda o listados de directorio. |
| `migration_import.max_import_bytes` | `1073741824` | Bytes totales de descarga de artefactos a lo largo de la importación. |
| `migration_import.overall_timeout_secs` | `300` | Plazo en segundos para el inventario y las descargas de artefactos. |
| `migration_import.max_redirects` | `5` | Máximo de redirecciones por cada solicitud al origen. Un presupuesto con el valor máximo representable se rechaza en el arranque. |

La importación verifica todos los artefactos antes de publicar en el catálogo, sin lotes ni cursor de reanudación. Si una ejecución excede el presupuesto, repetirla con los mismos límites no permite avanzar; el operador debe ajustar los límites. La publicación posterior se hace una entrada cada vez, por lo que un fallo en esa fase puede dejar entradas publicadas. Una cancelación o timeout durante el commit al almacén o la publicación en el catálogo tiene **resultado incierto**: la operación remota puede haberse completado aunque no haya respuesta. El intento de abortar el staging es de mejor esfuerzo y puede no ejecutarse si el plazo ya venció. El timeout no demuestra rollback; compruebe el almacén y el catálogo antes de reintentar. Las solicitudes al origen están sujetas a `proxy.allowed_hosts` y a sus permisos explícitos de red privada y HTTP.

El permiso administrativo se comprueba antes de contactar el origen. Además, para cada destino se evalúa el permiso de subida: si el administrador no lo tiene, la operación omite sus artefactos y los incluye como `skipped`, en lugar de publicarlos o devolver necesariamente un 403 global. En Nexus, si el endpoint de modalidades responde 404, 405, 410 o 501, se continúa sin modalidades; otras respuestas erróneas o documentos inválidos o truncados fallan la solicitud.

### 5.1 `[security]`

| Clave | Por defecto | Qué hace |
| --- | --- | --- |
| `oci_api_enabled` | `false` | Sirve la superficie de distribución OCI (`/v2`). |
| `investigation_api_enabled` | `false` | Sirve `/api/v1/investigations`. |
| `oci_upload_ttl_secs` | `3600` | Vida de una sesión de subida OCI sin actividad. |
| `oci_max_concurrent_uploads` | `64` | Sesiones de subida OCI simultáneas. |
| `auth_jwt_secret` | ninguno | Secreto HS256 de los JWT. Excluyente con `auth_jwks_path`. Nunca se serializa y el `Debug` lo oculta. |
| `auth_jwks_path` | ninguno | JWKS local para tokens RS256/ES256. Excluyente con `auth_jwt_secret`. |
| `auth_jwks_allow_single_key_without_kid` | `false` | Relaja la verificación del JWKS: un token **sin** cabecera `kid` puede verificarse contra el JWKS cuando este tiene **una sola** clave. Es una relajación deliberada (el valor por defecto es fail-closed) y un `kid` desconocido se rechaza **siempre**, tenga el JWKS una clave o muchas. |
| `auth_issuer` | ninguno | Emisor (`iss`) esperado. |
| `auth_audience` | ninguno | Audiencia (`aud`) esperada. |
| `authorization_policy_path` | ninguno | Paquete de políticas Cedar. |
| `authorization_schema_path` | ninguno | Esquema Cedar que valida el paquete. |

Regla del bloque de autenticación: si se define **cualquiera** de
`auth_jwt_secret`, `auth_jwks_path`, `auth_issuer`, `auth_audience`,
`authorization_policy_path` o `authorization_schema_path`, hay que definir
**juntos** exactamente uno de `auth_jwt_secret`/`auth_jwks_path`, más
`auth_issuer`, `auth_audience`, `authorization_policy_path` y
`authorization_schema_path`; ninguno puede estar vacío. Si no, el arranque
falla. `auth_jwks_allow_single_key_without_kid` queda **fuera** de esta regla:
es un interruptor de la verificación del JWKS y, por sí solo, no obliga a
declarar el bloque de autenticación.

Como las demás claves de `[security]`,
`auth_jwks_allow_single_key_without_kid` se fija por variable de entorno con
el patrón `HODEI_SECURITY__<CLAVE>` en mayúsculas (sección 2.1):
`HODEI_SECURITY__AUTH_JWKS_ALLOW_SINGLE_KEY_WITHOUT_KID`.

### 5.2 `[content]`, `[schema]`

| Clave | Por defecto | Qué hace |
| --- | --- | --- |
| `content.cas_path` | `./data/hodei.cas` | Ver sección 3. |
| `content.gc_grace_secs` | `86400` | Gracia antes de que un blob sin referencias sea reclamable por la recolección. Mínimo 1; en producción, horas. |
| `content.repair_source_path` | ausente | Directorio con una copia verificable de los blobs (réplica o directorio de blobs de un backup, mismo formato `<ab>/<cd>/<digest>`) desde el que `POST /api/v1/repair` puede reparar. Debe existir; el servicio solo lo lee. Debe ser distinto de `cas_path` y no estar dentro de él. Sin él, o en un arranque sin perfil de grafo, la reparación responde 501. |
| `content.repair_max_bytes` | `268435456` | Máximo de bytes que una reparación puede mover; también acota lo que lee/verifica del blob propio (por encima, 413). Debe ser > 0. |
| `content.migration_destination_path` | ausente | Directorio **existente** con formato del CAS que recibe las copias verificadas de `POST /api/v1/storage/migrate`. Distinto de `cas_path` y de `repair_source_path`, sin contención mutua. Debe existir y resolverse (canonicalización estricta: si no, el servicio no arranca). Sin él (o sin perfil de grafo) la migración responde 501. El origen nunca se escribe ni se borra. |
| `content.migration_destination` | ausente | El **segundo destino por referencia** de una migración (HSP-418, opt-in): lo que `migration_destination_path` no puede expresar, otro almacén S3 compatible, o un directorio por referencia. Tabla con `kind`: `kind = "filesystem"` y `path` (directorio existente, mismas reglas de exclusión que la forma por ruta), o `kind = "s3"` con la misma declaración que `[content.s3]` (`bucket`, `endpoint`, `region`, `tls`, `profile`, `part_size`, `max_inflight_parts`, `small_object_threshold`) para un cubo **distinto** del origen: el mismo cubo y endpoint es el almacén que el despliegue ya sirve y se rechaza al arrancar. Las credenciales nunca van aquí (las resuelve la cadena del SDK). Las dos claves de destino juntas (`migration_destination_path` y `migration_destination`) no arrancan: un despliegue nombra UN destino de migración. El destino entra por el mismo journal de ubicación y la misma autoridad Dgraph; switch, rollback y retirada siguen siendo operaciones explícitas con verificación y holds (HSP-325). |
| `content.migration_max_blob_bytes` | `268435456` | Mayor blob que una migración mueve; uno mayor en el origen es `too_large` y no se lee (el `verify` previo de una copia ya existente en el destino sí lee el destino, sin tope). Memoria: hasta 2 migraciones x este valor. Debe ser > 0. |
| `content.migration_max_request_bytes` | `1073741824` | Máximo de bytes copiados por petición (lo que no cabe queda `deferred`). Debe ser >= `migration_max_blob_bytes`. |
| `content.verified_spool_path` | `./data/hodei.verified-spool` | Directorio del *spool* privado de la lectura verificada (HSP-422, LSR-01): el contenido por encima de 1 MiB se verifica y sirve desde un fichero privado aquí. Ruta **desacoplada** del CAS a propósito: una que sea `cas_path`, lo contenga o esté contenida por él se rechaza en el arranque (el *spool* es disco efímero con presupuesto propio, `upload_budget.max_spool_bytes`, nunca la autoridad durable ni dentro de ella). Un lugar que no pueda crearse o escribirse detiene el arranque: sin él no hay descargas por encima de 1 MiB y no hay *fallback* al CAS ni al rootfs. El arranque recupera los restos propios de una vida anterior (ficheros `verified-<pid>-<nanos>-<contador>.spool`) sin borrar nada ajeno. |
| `content.hot_cache.enabled` | `false` | Caché caliente local de contenido ya verificado (HSP-416, LST-13), **opt-in**: apagada no se escribe nada en ningún disco y la lectura llega a la autoridad de contenido tal cual. Encendida, la segunda lectura de un mismo digest se sirve de un disco efímero local (NVMe, `emptyDir`) bajo cuota, y la autoridad solo paga el fallo de caché. No es una segunda fuente de verdad: perderla (caída del pod, directorio vaciado) es volver a frío, nunca un error ni una pérdida durable. La composición la monta DETRÁS del lector verificado y de las decisiones de autorización/trust, que se resuelven por petición con o sin caché: una revocación de acceso nunca se sirve desde un acierto de caché. |
| `content.hot_cache.path` | ausente | Directorio de la caché. Si falta, se deriva en `<cas_path>/hot-cache` (ubicación segura por construcción: la caché solo borra lo que ella misma indexó). Una ruta que sea `cas_path`, lo contenga o esté contenida por él se rechaza en el arranque: una eviction que pudiera alcanzar los blobs duraderos sería la caché borrando contenido. |
| `content.hot_cache.max_bytes` | `4294967296` | Cuota de la reserva en bytes; la caché nunca guarda más. Debe ser > 0 si la caché está encendida. Un objeto mayor que la cuota nunca se cachea. La eviction es LRU (por entradas y por bytes) y es atómica respecto al índice. |
| `content.hot_cache.max_entries` | `65536` | Tope de entradas: acota la memoria del índice y los inodos del directorio. Debe ser > 0 si la caché está encendida. |
| `content.hot_cache.entry_lease_secs` | `5` | Lease de revalidación: cuánto tiempo se puede servir un acierto sin preguntar a la autoridad si el contenido sigue ahí. Es el límite declarado de cuánto puede quedar invisible un borrado en la fuente para un digest caliente (misma forma que `trust.revocation_verify_secs`). `0` es el perfil estricto: cada acierto revalida (una consulta de existencia por lectura) y ningún acierto sobrevive a un borrado. |
| `content.manifest.min_bytes` | `1048576` | El contenido más pequeño que la ruta toma, en bytes: por debajo, el *buffer* reservado de la ruta estricta sale más barato que un bloque de evidencia y la ruta no estorba. |
| `content.located_read_max_bytes` | `1073741824` | Techo de cada lectura localizada del plano de datos (el mayor contenido que el plano admite). Debe ser mayor que cero; un techo cero se rechaza en el arranque, nunca se recorta en silencio. |
| `content.manifest.enabled` | `false` | Ruta de integridad por fragmentos (**opt-in**, apagada por defecto): el contenido cuya evidencia está registrada se sirve bloque a bloque, verificando cada bloque antes de servirlo, sin *spool* proporcional al objeto. Sin esta tabla la ruta no existe y las lecturas siguen la estricta. |
| `content.manifest.block_bytes` | `4194304` | Tamaño de un bloque de la evidencia sellada, en bytes. Acota la memoria que una lectura mantiene (un bloque cada vez) y hasta dónde llega la ruta: un manifiesto nombra un máximo de bloques, así que un bloque de este tamaño cubre como máximo `block_bytes` por ese límite de bytes de contenido; un contenido mayor no se sella y su lectura sigue la ruta estricta. Debe estar entre el mínimo admitido por el manifiesto y 64 MiB; un valor fuera de rango se rechaza en el arranque, nunca se recorta en silencio. |
| `content.s3.backend_version` | ausente | Versión del ancla del backend S3, **declarada y nunca sondeada**: no se gasta una escritura para descubrirla. Si falta, se hereda la suposición del ancla. |
| `schema.version` | ninguna | Versión concreta del esquema (opcional). |

#### Recuperación de temporales de la caché caliente

Si un reinicio encuentra algún elemento en el directorio `tmp` de la caché,
conserva su ocupación y no admite nuevas copias; las lecturas siguen recurriendo
al origen cuando no hay un acierto. También se bloquean las admisiones si el
inventario de entradas no se puede leer o contiene elementos inesperados en los
directorios de contenido: no se presupone que ocupen cero bytes. Corrige el
problema de acceso o investiga esos elementos antes de reiniciar; no los borres
sin acreditar su propiedad. La antigüedad o el nombre de un fichero no bastan
para demostrar que está abandonado. Para recuperar la admisión en Linux:

1. Identifica la ruta efectiva de `content.hot_cache.path` del despliegue y
   confirma que es el directorio de caché, **no el CAS durable**. Detén todas
   las instancias que puedan usarlo e impide sus reinicios automáticos durante
   la operación. Confirma también que no hay usuarios de versiones antiguas u
   otros programas que escriban allí sin respetar el bloqueo.
2. En el mismo sistema de archivos y espacio de nombres de montaje que usa el
   servicio, comprueba que existe el fichero regular `.cache.lock` de esa raíz y
   que no es un enlace simbólico. No lo borres ni lo sustituyas. Define
   `CACHE_ROOT` con la ruta absoluta confirmada y entra en una shell protegida:

   ```bash
   export CACHE_ROOT=/ruta/absoluta/de/la/cache
   flock -n -x "$CACHE_ROOT/.cache.lock" bash
   ```

   Se necesita `flock` de util-linux. Si el comando falla, **no limpies**:
   puede quedar una sesión o escritura activa, o el sistema de archivos puede
   no admitir el bloqueo. Mantén abierta la shell protegida durante toda la
   inspección y limpieza; no arranques el servicio desde ella.
3. Dentro de esa shell inspecciona `"$CACHE_ROOT/tmp"` y determina la propiedad
   de cada elemento con la información del despliegue. Retira **solo archivos
   concretos cuya pertenencia y abandono hayas confirmado**, sin comodines ni
   borrados recursivos; no sigas enlaces ni toques entradas desconocidas,
   `.cache.lock`, el CAS ni otros directorios. Si no puedes acreditar la
   propiedad, detente y conserva el elemento. La caché seguirá sin admitir
   copias mientras quede cualquier elemento en `tmp`.
4. Comprueba que `tmp` está vacío, sal de la shell protegida para liberar el
   bloqueo y arranca de nuevo el servicio con la configuración prevista.
   Verifica que la lectura desde el origen funciona y, tras una lectura de un
   objeto elegible, que aparece su copia por digest en la raíz de la caché. La
   existencia de esa copia no demuestra por sí sola que la siguiente lectura
   haya sido un acierto. Si la limpieza falla o quedan elementos sin identificar,
   no declares recuperada la admisión.

El bloqueo es **consultivo**: protege solo frente a participantes que usan el
mismo fichero y respetan el mismo protocolo. No acredita exclusión frente a
programas ajenos ni en sistemas de archivos distribuidos sin soporte de bloqueo
validado. En esos casos no apliques el procedimiento hasta asegurar el acceso
exclusivo por otros medios.

### 5.3 `[investigation]`

| Clave | Por defecto | Qué hace |
| --- | --- | --- |
| `max_evidence` | `100` | Piezas de evidencia por investigación. |
| `max_relations` | `400` | Relaciones por investigación. |
| `max_bytes` | `262144` | Bytes de contenido de evidencia (256 KiB). |
| `max_question_length` | `2000` | Longitud máxima de la pregunta, en caracteres. |
| `graph_tenant_template` | `hrn:hodei:artifacts:{region}:{account}:artifact/{account}` | Plantilla HRN del inquilino del grafo; debe producir un HRN válido. |

### 5.4 `[trust]`

| Clave | Por defecto | Qué hace |
| --- | --- | --- |
| `policy_file` | ninguna | JSON con la política de confianza. Sin ella toda promoción se rechaza con decisión registrada. |
| `risk_catalog_file` | ninguna | JSON que mapea HRN de aviso a severidad (`critical` u `other`). |
| `policy_id` | `default` | Identificador bajo el que se activa la política. |
| `grant_max_validity_secs` | `86400` | Techo de vigencia de una concesión nueva. Mínimo 1. |
| `sweep_interval_secs` | `60` | Intervalo del barrido que reevalúa concesiones; `0` desactiva el bucle. |
| `revocation_verify_secs` | `5` | Plazo con el que la caché de admisión consulta la marca de agua de invalidación de la autoridad compartida (HSP-320): cota de cuánto puede un nodo seguir honrando una confianza revocada por otro. `0` consulta en cada petición. |
| `cache_max_entries` | `65536` | Tope de concesiones que guarda en memoria la caché de admisión (HSP-330). Rango válido: 1 a 1048576; fuera de rango, o un campo desconocido en `[trust]`, detiene el arranque. Al llenarse se desaloja la entrada usada hace más tiempo (LRU determinista). Es un tope de memoria, no de confianza: una entrada desalojada se vuelve a leer del ledger vivo, de modo que bajarlo solo cuesta lecturas extra, nunca un permiso de más ni una revocación perdida; no añade latencia de revocación. |
| `passport_verification_file` | ninguna | JSON con las raíces de confianza del pasaporte (ver [`passport-verify.md`](../security/passport-verify.md)). Sin él, `POST /api/v1/passports/verify` responde 501. Un fichero inválido detiene el arranque. |

### 5.5 `[proxy]`

| Clave | Por defecto | Qué hace |
| --- | --- | --- |
| `allowed_hosts` | `[]` | Anfitriones a los que el servicio puede conectarse. Vacía = ninguna salida. |
| `allowed_credentials` | `[]` | Nombres de variables de entorno que un repositorio puede usar como credencial de upstream. |
| `connect_timeout_secs` | `5` | Conexión y resolución de nombre. |
| `total_timeout_secs` | `300` | Duración total de una resolución. |
| `max_bytes` | `1073741824` | Bytes máximos de una descarga (1 GiB); un repositorio solo puede bajarlo. |
| `max_concurrent` | `8` | Descargas simultáneas. |
| `offline` | `false` | Si es `true`, no sale ninguna petición y solo se sirve lo ya almacenado con recibo. |

### 5.6 `[quota]`

| Clave | Por defecto | Qué hace |
| --- | --- | --- |
| `max_stored_bytes_per_account` | sin límite | Bytes almacenados por cuenta. `0` se rechaza. La cuota de bytes almacenados la decide **una autoridad durable** (el grafo): sobrevive a un reinicio y todas las réplicas del despliegue leen la misma. Un despliegue sin esa autoridad no arranca con el valor puesto: una cuota que no se puede cumplir no se anuncia. |
| `max_concurrent_uploads_per_account` | sin límite | Subidas simultáneas por cuenta. Es **rate shaping**: vive en memoria, es best-effort y un reinicio lo olvida. |
| `retry_after_secs` | `1` | Valor de `Retry-After` cuando se rechaza por concurrencia. Mínimo 1. |

`GET /api/v1/account/usage` dice de qué tipo es cada número: los bytes
almacenados y los bytes en vuelo los lleva la autoridad durable (o no los
lleva nadie, y se dice), y los contadores de sesión son los del proceso.

Sin `max_stored_bytes_per_account` no se abre autoridad durable (hace
falta el límite para prometerla) y los bytes almacenados que devuelve son
el contador de regulación del proceso que responde. La liquidación de una
subida se aplica en ese mismo proceso antes de responder el `201`, así que
su lectura inmediata ya la refleja —no hay retardo de contabilización—;
otra réplica, que no sirvió esa subida, puede responder `0` (o solo los
bytes que ella sirvió), y un reinicio lo olvida. El contenido subido sí
vive en el almacén de contenido (CAS/S3): este contador no se deriva de
él, y un digest que el CAS ya tenía se adopta con cero bytes nuevos. Con
el límite configurado, la autoridad del grafo es la que cuenta y todas
las réplicas leen lo mismo.

### 5.7 `[public_url]`

| Clave | Por defecto | Qué hace |
| --- | --- | --- |
| `public_base_url` | ninguna | URL pública del despliegue, la que el registro comunica a sus clientes. |
| `trusted_proxies` | `[]` | Direcciones (`10.0.0.1`) o redes (`10.0.0.0/8`) de los proxys inversos cuyas cabeceras `Forwarded` se aceptan. Vacía = se ignoran. |

### 5.9 `[graph]`

La sección `[graph]` declara la **autoridad del grafo**: el Alpha de Dgraph
que el servicio lee y escribe por gRPC. Es opcional (`AppConfig.graph` es un
`Option`). El perfil de ejemplo es
[`config/dgraph.toml`](../../config/dgraph.toml) (`RUN_MODE=dgraph`); la
validación estructural vive en `crates/hodei-graph-client/src/config.rs`.

No hay *fallbacks* implícitos: sin `endpoint` no se prueba `localhost`, con TLS
sin CA no se confía en el almacén del sistema y con credenciales incompletas no
se entra como anónimo. Todo lo que no se declara es un error tipado.

| Clave | Por defecto | Variable de entorno | Qué hace |
| --- | --- | --- | --- |
| `graph.endpoint` | obligatoria | `HODEI_GRAPH__ENDPOINT` | `host:port` del gRPC del Alpha, **sin esquema** (`https://...` se rechaza) y con puerto explícito entre 1 y 65535. Si TLS se usa o no lo decide `graph.tls.enabled`, no el texto del endpoint. |
| `graph.tls.enabled` | obligatoria | `HODEI_GRAPH__TLS__ENABLED` | Si la conexión usa TLS. `false` es una decisión escrita, nunca un defecto. La tabla `[graph.tls]` es obligatoria aunque sea plana. |
| `graph.tls.ca_cert_path` | ninguna | `HODEI_GRAPH__TLS__CA_CERT_PATH` | CA raíz en PEM que firmó el certificado del servidor. **Obligatoria si `enabled = true`**: el clúster Dgraph emite su propia CA. |
| `graph.tls.client_cert_path` | ninguna | `HODEI_GRAPH__TLS__CLIENT_CERT_PATH` | Certificado de cliente para TLS mutuo. Exige `client_key_path`. |
| `graph.tls.client_key_path` | ninguna | `HODEI_GRAPH__TLS__CLIENT_KEY_PATH` | Clave de cliente para TLS mutuo. Exige `client_cert_path`. |
| `graph.tls.server_name` | ninguna | `HODEI_GRAPH__TLS__SERVER_NAME` | Nombre DNS con el que se verifica el certificado, para cuando el Alpha se alcanza por dirección pero el certificado se emitió para el nombre del nodo (`dgraph cert --nodes ...`). Sin él se verifica contra el host del endpoint. |
| `graph.credentials.userid` | ninguna | `HODEI_GRAPH__CREDENTIALS__USERID` | Usuario ACL (por ejemplo `groot`). No puede estar vacío. |
| `graph.credentials.password` | ninguna | `HODEI_GRAPH__CREDENTIALS__PASSWORD` | Contraseña ACL. No puede estar vacía; el `Debug` y la serialización la ocultan (`[REDACTED]`). Inyéctala por entorno, no en el fichero. |
| `graph.connect_timeout_ms` | `5000` | `HODEI_GRAPH__CONNECT_TIMEOUT_MS` | Cota del *handshake* TCP/TLS/HTTP2. `0` se rechaza. |
| `graph.request_timeout_ms` | `10000` | `HODEI_GRAPH__REQUEST_TIMEOUT_MS` | Cota de cada RPC (login, comprobación de salud, consulta DQL). `0` se rechaza. |
| `graph.namespace` | `0` | `HODEI_GRAPH__NAMESPACE` | Namespace ACL del login. `0` es el namespace guardián de un clúster Dgraph estándar. Es una clave de `[graph]`, no de `[graph.credentials]`. |

`graph.credentials` es opcional, pero si se declara el par debe estar
completo (`userid` y `password`). Sin él, el cliente no intenta ningún login y
toda llamada autenticada falla de forma explícita si el servidor lo exige.

#### Sin `[graph]` no hay perfil

El grafo es la **única autoridad** de los metadatos. El motor embebido
(SurrealDB sobre RocksDB) y la feature `legacy` se retiraron (HSP-213,
HSP-314 F4); no hay *fallback* entre autoridades: metadatos que viven en dos
sitios son metadatos en los que ninguna restauración se puede confiar.

- Si falta `[graph]`, el arranque termina con `GRAPH_PROFILE_REQUIRED`
  (`src/config.rs`), que indica declarar `[graph]` y usar `RUN_MODE=dgraph`; un
  almacén local de una versión anterior hay que migrarlo con una versión que
  aún traía las herramientas de operador.
- Un `database.db_type` distinto de `dgraph` (por ejemplo `rocksdb`) se rechaza
  con `Unsupported database type '<valor>'. Only 'dgraph' is supported`.
- Si `[graph]` es inválido (por ejemplo, endpoint con esquema o TLS sin CA), el
  arranque falla con el error tipado del cliente de grafo, sin conectarse.

### 5.9 `[signing]`

El mirror de providers de Terraform necesita firmar URLs. Terraform descarga el
zip de un provider **sin enviar ninguna credencial** (ni el bloque
`credentials` ni netrc), así que el documento de versión que el mirror entrega
a un lector autenticado (`<versión>.json`) declara, para cada plataforma, una
URL del zip firmada y de corta vida. Esa URL solo sirve para ese zip, de ese
repositorio, a esa cuenta, hasta que expira; canjearla no necesita
`Authorization` y no sirve para nada más. Cedar se evalúa al emitirla y la
puerta de confianza (canal `trusted`) se vuelve a aplicar, por digest, al
canjearla.

La firma es HMAC-SHA256 sobre método, ruta, repositorio, cuenta, principal,
expiración e id de clave. El secreto lo pone **solo el operador**: no hay clave
por defecto y nada se deriva del secreto JWT ni del JWKS.

**Limitación aceptada: el canje no reevalúa Cedar.** Cedar decide al *emitir* la
URL; al canjearla solo se comprueban la firma, la expiración y la puerta de
confianza (canal `trusted`, por digest). Una revocación de política, de
principal o de cuenta, o la baja de un usuario, **solo surte efecto cuando
caduca la URL ya emitida**: 300 s por defecto y, como mucho, 3600 s más 5 s de
tolerancia de reloj. Quien necesite que una retirada sea inmediata debe acortar
`ttl_secs`, o rotar la clave retirando la que firmó la URL (sección de rotación
más abajo); retirar un digest del canal `trusted` sí corta el canje al instante.

| Clave | Por defecto | Qué hace |
| --- | --- | --- |
| `keys` | `[]` | El anillo de claves. La **primera** firma y **todas** verifican. Cada entrada es `{ id = "...", secret_file = "..." }` o `{ id = "...", secret_env = "..." }` (exactamente una de las dos). Máximo 8. |
| `ttl_secs` | `300` | Vida de una URL emitida, en segundos. Mínimo 1, máximo 3600. |

Reglas del anillo:

- `id`: de 1 a 32 caracteres entre letras, dígitos, `-` y `_`; sin repetidos.
  Viaja en la URL, así que nombra la clave y no revela nada de ella.
- `secret_file` es una ruta a un fichero con el secreto; `secret_env` es el
  **nombre** de la variable de entorno que lo contiene. El secreto no se
  escribe nunca en el TOML (un campo `secret` literal se rechaza). Los
  espacios y saltos de línea de los extremos se ignoran.
- El secreto debe tener al menos **32 bytes**. Un secreto más corto, un
  fichero que no se puede leer o una variable ausente **impiden el
  arranque**, con un mensaje que nombra la clave y nunca el secreto.
- Todas las réplicas reciben el **mismo** anillo: una URL emitida por una
  réplica la verifica cualquier otra.
- En variables de entorno el anillo se escribe con índices:
  `HODEI_SIGNING__KEYS__0__ID`, `HODEI_SIGNING__KEYS__0__SECRET_FILE` (o
  `HODEI_SIGNING__KEYS__0__SECRET_ENV`), `HODEI_SIGNING__KEYS__1__ID`, …; el
  índice 0 es la clave que firma. El TTL es `HODEI_SIGNING__TTL_SECS`.
- La verificación tolera 5 segundos de desfase de reloj entre réplicas, y no
  cree una expiración más lejana que el TTL máximo más esos 5 segundos.

Sin ninguna clave el mirror **falla cerrado**: el arranque lo avisa en el log
(`no signing key is configured`), el documento de versión responde
`503` con un mensaje explícito y no emite URLs de zip. El resto del mirror (el
índice y la lectura autenticada del zip) sigue funcionando; un cliente
Terraform, en cambio, no puede instalar providers.

Generar una clave y arrancar con ella:

```bash
install -d -m 0700 secrets
openssl rand -hex 32 > secrets/signing-key      # 64 caracteres hexadecimales
chmod 0400 secrets/signing-key                  # legible por el UID del servicio (10001 en la imagen)
```

```toml
[signing]
keys = [{ id = "2026-11", secret_file = "/run/secrets/hodei-signing-key" }]
ttl_secs = 300
```

Rotar una clave sin cortar las URLs en vuelo (el TTL es de minutos, así que
cada paso espera, como mínimo, `ttl_secs` más 5 segundos):

1. **Añadir la nueva detrás**: `keys = [{ id = "A", … }, { id = "B", … }]`.
   Reinicia **todas** las réplicas con el mismo anillo: ahora todas verifican
   con B, y A sigue firmando.
2. **Promover la nueva**: `keys = [{ id = "B", … }, { id = "A", … }]` y
   reinicia. B firma; A solo verifica lo que ya está en vuelo.
3. **Retirar la antigua**: `keys = [{ id = "B", … }]` tras esperar el TTL.
   Lo que firmó A deja de verificar (y ya había caducado).

Si una clave se filtra, retírala del anillo de inmediato: las URLs firmadas con
ella dejan de verificar en el siguiente reinicio, sin esperar al TTL.

### 5.10 `[upload_budget]`

El bloque `[upload_budget]` es el **presupuesto global de las subidas de
paquetes** (npm y PyPI): separa los bytes de metadatos de los bytes del
artefacto decodificado y acota lo que el despliegue puede tener en vuelo a la
vez, para que un pico de subidas simultáneas no multiplique la memoria del
proceso sin tope. Sin este bloque, los valores por defecto de la tabla son los
que se aplican.

Es un presupuesto **global del servicio**, no **por cuenta**: el límite por
cuenta vive en `[quota]` (sección 5.6) y el tamaño del cuerpo de la petición
en `server.max_body_size` (sección 3).

| Clave | Por defecto | Variable de entorno | Qué hace |
| --- | --- | --- | --- |
| `max_metadata_bytes` | `262144` (256 KiB) | `HODEI_UPLOAD_BUDGET__MAX_METADATA_BYTES` | Bytes máximos de metadatos de una petición de subida: los campos de texto del formulario multipart de PyPI y las partes que se ignoran; en npm, el JSON **sin** el tarball en base64, más los cuerpos de `dist-tag` y de deprecate. Superado, la subida se rechaza con `413`. |
| `max_payload_bytes` | ausente (hereda `server.max_body_size`) | `HODEI_UPLOAD_BUDGET__MAX_PAYLOAD_BYTES` | Bytes máximos del artefacto **decodificado** de una subida npm o PyPI. Si se declara, no puede ser `0` ni superar `server.max_body_size`; un valor incoherente detiene el arranque. |
| `max_in_flight_bytes` | `134217728` (128 MiB) | `HODEI_UPLOAD_BUDGET__MAX_IN_FLIGHT_BYTES` | Presupuesto global de memoria en vuelo, compartido por todas las subidas npm y PyPI concurrentes. No puede ser `0`, no puede pasar de `u32::MAX` y no puede ser menor que `max_metadata_bytes`; si no, el arranque falla. El valor por defecto está elegido para que quepa una subida npm de 50 MiB con su pico de cable más decodificado. |
| `max_concurrent_uploads` | `16` | `HODEI_UPLOAD_BUDGET__MAX_CONCURRENT_UPLOADS` | Subidas npm y PyPI en vuelo a la vez en todo el despliegue. `0` se rechaza. |
| `acquire_timeout_ms` | `5000` (5 s) | `HODEI_UPLOAD_BUDGET__ACQUIRE_TIMEOUT_MS` | Tiempo, en milisegundos, que una subida espera por capacidad del presupuesto global antes de fallar cerrado. `0` desactiva la espera: la subida se rechaza de inmediato si el presupuesto está saturado. |
| `retry_after_secs` | `1` | `HODEI_UPLOAD_BUDGET__RETRY_AFTER_SECS` | Segundos que anuncia la cabecera `Retry-After` cuando el presupuesto global está saturado. Mínimo 1. |
| `profile` | ausente (`balanced`) | `HODEI_UPLOAD_BUDGET__PROFILE` | El paquete con nombre de los límites conjuntos (HSP-403): `lean`, `balanced` o `throughput`. Ausente = `balanced`: lo de siempre más las clases conjuntas. Un nombre fuera del conjunto se rechaza enumerando los declarados; un perfil declarado exige una memoria mínima (`lean` ≥ 1 MiB, `balanced` ≥ 4 MiB, `throughput` ≥ 16 MiB). Los valores explícitos de las claves siguientes ganan al perfil. |
| `max_concurrent_validations` | del perfil (`balanced`: 4) | `HODEI_UPLOAD_BUDGET__MAX_CONCURRENT_VALIDATIONS` | Turnos propios de la CPU de validación estructural, desacoplados del torno de subidas. `0` se rechaza. |
| `max_multipart_sessions` | del perfil (`balanced`: 4) | `HODEI_UPLOAD_BUDGET__MAX_MULTIPART_SESSIONS` | Sesiones de staging en vivo (subidas multipart) a la vez. `0` se rechaza. |
| `max_multipart_bytes` | del perfil (`balanced`: media del presupuesto) | `HODEI_UPLOAD_BUDGET__MAX_MULTIPART_BYTES` | Bytes que la clase `multipart` sostiene a la vez: las partes pendientes y la que se está construyendo, entre todas las sesiones. No puede ser `0`, ni pasar de `u32::MAX`, y debe quedarse **por debajo** de `max_in_flight_bytes` (la igualdad dejaría a la clase dibujar el presupuesto entero); con backend S3 declarado debe caber una sesión completa (`part_size * (max_inflight_parts + 1)`), y si no, el arranque falla nombrando los dos lados. |
| `max_maintenance_transfers` | del perfil (`balanced`: 1) | `HODEI_UPLOAD_BUDGET__MAX_MAINTENANCE_TRANSFERS` | Transferencias de mantenimiento (barridos de recolección, verificación, reparaciones) a la vez. `0` se rechaza. |
| `max_maintenance_bytes` | del perfil (`balanced`: un cuarto del presupuesto) | `HODEI_UPLOAD_BUDGET__MAX_MAINTENANCE_BYTES` | Bytes que el mantenimiento sostiene a la vez: una **participación** del presupuesto, nunca el todo, para que un barrido no monopolice el tráfico interactivo. No puede ser `0`, ni pasar de `u32::MAX`, y debe quedarse **por debajo** de `max_in_flight_bytes`: la igualdad dejaría a un solo barrido dibujar cada byte de la réplica. |
| `max_concurrent_per_account` | `0` (ilimitado declarado) | `HODEI_UPLOAD_BUDGET__MAX_CONCURRENT_PER_ACCOUNT` | Reservas en vivo por cuenta: la equidad del presupuesto, que satura igual para todas, no dice si un blob existe y jamás sustituye a la autorización por petición. `0` es el ilimitado **declarado** y es válido. |
| `max_spool_bytes` | `2147483648` (2 GiB) | `HODEI_UPLOAD_BUDGET__MAX_SPOOL_BYTES` | Techo del disco de staging, en bytes: el *spool* es su propio presupuesto, no el de RAM. Es **finito por defecto** (HSP-422, LSR-01): un presupuesto de disco no declarado ya no equivale a ilimitado; el valor debe alinearse con el disco efímero que el despliegue da al *spool* (en el chart, `verifiedSpool.size` y su cuota coinciden). `0` explícito sigue siendo el ilimitado **declarado** y es válido. La aritmética convierte a permisos de 1 MiB: cualquier tamaño que el propio techo sostiene se admite, y solo se rechaza lo que ningún permiso puede expresar (por encima de `u32::MAX` × 1 MiB). |
| `deployment_replicas` | `1` | `HODEI_UPLOAD_BUDGET__DEPLOYMENT_REPLICAS` | Réplicas que ejecuta el despliegue. El techo del despliegue es por réplica × réplicas, **expuesto** para operación y observabilidad y jamás un semáforo: cada réplica sigue aplicando su propio presupuesto, porque el semáforo de un proceso no conoce las réplicas en las que no vive. `0` se rechaza. |

Dos rechazos que no se confunden: una subida que **por sí sola** necesita más
de lo que concede el presupuesto global entero se rechaza al instante con
`413` (`payload too large`); una subida que espera más de `acquire_timeout_ms`
por capacidad se rechaza con `503` (`unavailable`) y su `Retry-After`.

### 5.11 `[tiering]`

La clave `tiering` de la configuración es la tabla `[tiering]` del fichero: el
**asesor de tiering** (HSP-326). `GET /api/v1/storage/tiering/advice` recomienda,
por digest, el tier en el que viviría un blob **dados los hechos que la
plataforma tiene de verdad**, y cita cada hecho que usó. Por defecto es de **solo
lectura** y nunca coloca nada. La mitad aplicable (HSP-418) es **opt-in**:
solo con `placement_enabled = true` puede construirse el ejecutor de colocación,
y aun así ninguna colocación ocurre sin una **decisión explícita** que nombre el
digest, el tier y quién decidió — no hay planificación, ni temporizador, ni ruta
alguna que coloque por recomendación. Una colocación copia y verifica con la
maquinaria de migración del despliegue y cambia las lecturas solo por el journal
de ubicación; nunca retira el origen ni borra nada. Sin este bloque el endpoint
responde `501` (`E_TIERING_UNAVAILABLE`), porque no hay escalera que aplicar.

Un blob es **elegible** para un tier cuando se cumplen todas sus condiciones:
tiene al menos `min_age_secs` de antigüedad (si el almacén no guarda fecha, la
edad se desconoce y solo cumple un tier con `min_age_secs = 0`), mide al menos
`min_size_bytes` y lo nombran como mucho `max_references` raíces del
repositorio. La recomendación es el tier elegible **más frío**; el más caliente
no lleva condiciones, así que siempre hay uno. Los hechos globales de uso no se inventan: permanecen en `missing_facts`.
La captura del adaptador de activos de `/repository/...` es independiente del
asesor: agrega por cuenta, repositorio solicitado, digest y hora en este proceso,
con 24 horas de retención perezosa y un máximo global de 10000 ventanas. No es
persistente ni incluye otras réplicas, otras rutas o respuestas derivadas. La
respuesta del asesor expone totales retenidos en `observed_usage`; la cobertura
siempre es parcial. HEAD y el primer sondeo del cuerpo del servidor fijan el
último acceso; terminar o cancelar no lo actualiza. Los bytes y el fin son hechos
del servidor, no prueba de recepción, instalación ni ejecución del cliente.

La tabla opcional `[tiering.usage_guard]` no tiene umbrales implícitos. Si falta,
la selección conserva la política de edad/tamaño/referencias. Si existe, una
lectura reciente o suficientes inicios observados aplazan la recomendación fría
al tier base, con estado `deferred` y la comparación medida. Sin señal positiva,
la historia parcial no prueba poco uso: estado `unknown`, `recommended_tier`
y `monthly_cost_micro` nulos. `base_recommended_tier` y
`base_monthly_cost_micro` conservan la selección estimada sin el guard. El guard
no ejecuta ni autoriza movimientos; las decisiones explícitas de colocación
siguen su contrato separado. La regla de edad sigue siendo desde escritura,
no se reinterpreta como lectura.

```toml
# Ejemplo de política explícita del operador, no valores predeterminados.
[tiering.usage_guard]
recent_access_secs = 900
frequency_window_secs = 3600
min_observed_starts = 10
```

`recent_access_secs` admite 1..86400; `frequency_window_secs`, múltiplos de
3600 entre 3600 y 86400; `min_observed_starts` debe ser positivo. Los tres campos
son obligatorios al declarar la tabla. La frecuencia cuenta inicios, también
incompletos, de ventanas horarias cuyo inicio cae dentro del intervalo indicado:
es un límite inferior, nunca una extrapolación de contadores globales. La
captura parcial actual no permite certificar enfriamiento con el guard activo.
Las ventanas con inicio o último acceso futuros (también dentro de la misma
hora tras retroceder el reloj), o sin instante de acceso, se excluyen tanto de
recencia como de frecuencia. Sin otra señal válida, el resultado es Unknown,
no cero actividad ni una recomendación fría.
Los costes siguen siendo estimaciones de precios configurados, no facturación.
Con `usage_guard` activo, el mínimo de `max_response_bytes` se calcula con el
serializador y los constructores de respuesta de producción: incluye contadores
`u64` máximos, costes de hasta 39 dígitos, ocho tiers de 32 bytes, sus motivos,
repositorio de 128 caracteres ASCII y digest/cursor SHA-512. Un valor inferior
se rechaza al validar/construir, con `usage_guard requires max_response_bytes >= N`.
La cota reserva una entrada completa acotada; claves/digests heredados no
validados u otras entradas extraordinarias siguen pudiendo producir 413.
Sin `usage_guard` se conserva el mínimo histórico de 1024, sin cambios de defaults.

| Clave | Por defecto | Variable de entorno | Qué hace |
| --- | --- | --- | --- |
| `usage_guard` | ausente | — (tabla opcional del fichero) | Aplaza el frío ante actividad medida; devuelve Unknown cuando no hay cobertura suficiente. |
| `cost_unit` | `"USD"` | `HODEI_TIERING__COST_UNIT` | Etiqueta de las cifras de coste. De 1 a 8 caracteres alfanuméricos. |
| `tiers` | obligatoria | — (solo en el fichero) | La escalera de tiers, **del más caliente al más frío**: entre 1 y 8 entradas (`[[tiering.tiers]]`). Ver la tabla de abajo. |
| `max_digests` | `200` | `HODEI_TIERING__MAX_DIGESTS` | Dígests que una respuesta puede asesorar (1 a 1000). Es también el tope del parámetro `limit` de la petición. |
| `max_rows` | `10000` | `HODEI_TIERING__MAX_ROWS` | Filas del ledger que una petición puede leer (1 a 100000). |
| `max_response_bytes` | `262144` (256 KiB) | `HODEI_TIERING__MAX_RESPONSE_BYTES` | Bytes máximos de una respuesta (1024 a 4 MiB). |
| `timeout_secs` | `20` | `HODEI_TIERING__TIMEOUT_SECS` | Plazo de una petición (1 a 120). Vencido, la respuesta es `504`. |
| `max_concurrent` | `4` | `HODEI_TIERING__MAX_CONCURRENT` | Peticiones asesoradas a la vez (1 a 32). Sin sitio, la respuesta es `429` (`E_TIERING_BUSY`). |
| `placement_enabled` | `false` | `HODEI_TIERING__PLACEMENT_ENABLED` | HSP-418: hace al asesor **aplicable** (opt-in). Solo con esta clave a `true` puede construirse el ejecutor de colocación sobre la maquinaria de migración del despliegue (`content.migration_destination` o `migration_destination_path`), y toda colocación exige una decisión explícita que nombre digest, tier y quién decidió: los hechos del blob deben satisfacer el tier elegido (una edad desconocida no satisface un `min_age_secs > 0`). `false` — el valor por defecto — deja el asesor de solo lectura para siempre: nada coloca nada por recomendación. |

Cada entrada de la escalera (`[[tiering.tiers]]`):

| Clave | Por defecto | Qué hace |
| --- | --- | --- |
| `name` | obligatoria | Nombre del tier: `[a-z0-9_-]{1,32}`, único en la escalera. |
| `monthly_cost_micro_per_gib` | obligatoria | Lo que cuesta un GiB al mes en ese tier, en millonésimas de `cost_unit`. |
| `min_age_secs` | `0` | Antigüedad mínima (segundos desde la última escritura o reutilización) que debe tener el blob. |
| `min_size_bytes` | `0` | Tamaño mínimo (bytes) que debe tener el blob: un blob diminuto no compensa moverlo. |
| `max_references` | ausente | Raíces del repositorio que como mucho pueden nombrar el digest: un blob muy compartido se queda caliente. |

Reglas de la escalera, todas ellas comprobadas al arrancar:

- El primer tier es la **base**: no lleva condiciones (`min_age_secs = 0`,
  `min_size_bytes = 0` y sin `max_references`).
- Los tiers van **del más caliente al más frío**: ninguno puede costar más que
  el anterior, y la antigüedad mínima no puede bajar.
- `min_age_secs` no puede pasar de diez años.

`tiers` es una **lista de tablas** y no se puede fijar por variable de entorno:
`HODEI_TIERING__TIERS__0__NAME` no produce una lista, y el arranque falla al
deserializarla. La escalera va en el fichero de perfil; el resto de las claves
de la tabla sí admiten variable de entorno.

### 5.12 `[packslip]`

La sección `[packslip]` activa el **perfil Packslip** (HSP-378): las listas
firmadas de releases y de aprobaciones que lee un cliente `mise` con su
backend `packslip:` (<https://packslip.dev/release/v1/>). El despliegue
publica la lista de releases de su propio proyecto y firma las listas de
aprobación de los proyectos de otros fabricantes. El detalle del perfil está
en [`packslip.md`](packslip.md).

El perfil tiene **tres identidades y tres claves distintas**, y el arranque lo
comprueba: si la clave del *publisher* y la del *stamper* son la misma, o si
alguna clave de fabricante coincide con cualquiera de las dos, o si dos claves
de fabricante son la misma, el despliegue **no arranca**. La comparación es por
*key id* y por material de la clave, nunca por la ruta: la misma clave escrita
en dos ficheros es la misma clave, y dos ficheros distintos no son dos claves
distintas. Una aprobación firmada con la clave del *publisher* podría leerse
como la firma del *publisher*, y una aprobación jamás puede ser eso.

Las claves se nombran por **ruta** y nunca se escriben en la configuración: una
clave en un fichero de configuración es una clave en cada copia de ese
fichero. Una clave configurada que no se puede leer impide el arranque, igual
que un par de clave pública y clave secreta declarado a medias.

| Clave | Por defecto | Variable de entorno | Qué hace |
| --- | --- | --- | --- |
| `enabled` | `false` | `HODEI_PACKSLIP__ENABLED` | Si el despliegue publica el perfil Packslip. Con `false` no existe ninguna ruta del perfil y el despliegue responde `404` en ellas. |
| `account` | ninguna | `HODEI_PACKSLIP__ACCOUNT` | La cuenta en la que publica el despliegue. El perfil firma **siempre** sobre esta cuenta: las listas que sirve describen el repositorio del despliegue y nunca el de quien pregunta. Sin ella, el despliegue firmaría con su clave de *publisher* una lista del repositorio que tenga el llamante, y esa lista sería indistinguible de una lista de las releases del propio despliegue. Es **obligatoria** cuando el perfil está activo: un despliegue que no dice en qué cuenta publica no arranca. Las listas solo se sirven a un principal de esta cuenta: el núcleo de la autorización no autoriza a un principal sobre el recurso de otra cuenta, y una petición de otra cuenta recibe `403`. |
| `project` | ninguna | `HODEI_PACKSLIP__PROJECT` | El proyecto que Hodei publica como herramienta propia: un nombre de host, como `mytool.example.com`. Debe ser el **host** de `public_base_url` (sección 5.7), porque un cliente lee la lista de releases de un proyecto de dominio en el host del proyecto; si no lo es, la lista de releases no se sirve. Un `project` que no sea un nombre de host impide el arranque. |
| `repository` | ninguna | `HODEI_PACKSLIP__REPOSITORY` | El repositorio raw **alojado** donde viven los bundles y los artefactos de las releases. Un repositorio *proxy* o *group* no es un publicador: la superficie de listas responde `404` en ellos. |
| `publisher_key_path` | ninguna | `HODEI_PACKSLIP__PUBLISHER_KEY_PATH` | Ruta de la clave secreta con la que Hodei firma la lista de releases de su propio proyecto. |
| `publisher_public_key_path` | ninguna | `HODEI_PACKSLIP__PUBLISHER_PUBLIC_KEY_PATH` | Ruta de la clave pública que va con `publisher_key_path`. Las dos van juntas: una sin la otra impide el arranque. |
| `stamper_key_path` | ninguna | `HODEI_PACKSLIP__STAMPER_KEY_PATH` | Ruta de la clave secreta con la que Hodei firma las listas de aprobación de los proyectos de otros fabricantes. |
| `stamper_public_key_path` | ninguna | `HODEI_PACKSLIP__STAMPER_PUBLIC_KEY_PATH` | Ruta de la clave pública que va con `stamper_key_path`. Las dos van juntas: una sin la otra impide el arranque. |
| `vendor_public_key_paths` | `[]` | — (solo en el fichero) | Rutas de las claves públicas de los fabricantes. Hodei verifica el bundle de un fabricante con ellas **antes** de aprobarlo: sin esa clave, la lista de aprobación no nombra ninguna release de ese fabricante, porque una aprobación de una release que nadie verificó no es una aprobación. Es una clave de lista y **no se puede fijar por variable de entorno**: el entorno escribe un valor por variable y esa lista llegaría como una cadena donde la configuración espera una secuencia, y la carga de la configuración —y con ella el arranque— fallaría con `invalid type: string, expected a sequence`. Va en el fichero. |
| `list_ttl_secs` | `86400` (24 h) | `HODEI_PACKSLIP__LIST_TTL_SECS` | Validez de una lista firmada, en segundos. La lista se firma al servirse, así que este es el plazo en el que un consumidor que la leyó una vez puede actuar sobre ella. Un valor de `0` publica una lista **ya expirada**: el consumidor la rechaza por `expires_at`, y el despliegue la sirve sin error. |

La superficie del perfil (`/.well-known/packslip.json` y
`/.well-known/packslip/{proyecto}.json`) **no depende de la superficie
`raw`** (`security.raw_api_enabled`, sección 5.1): un despliegue que publica
el perfil responde en esas rutas aunque la superficie `raw` esté cerrada, y
responde `404` en ellas cuando el perfil está desactivado.

### 5.13 `[mcp.mirror]`

La sección `mcp.mirror` declara el **espejo** del registro oficial de MCP. Es **opcional**: sin esta sección el despliegue no espeja, y la capacidad `mcp_mirror` de `GET /api/v1/capabilities` vale `false` con el motivo `the MCP registry mirror is not configured in this deployment`.

| Clave | Por defecto | Qué hace |
| --- | --- | --- |
| `ttl_secs` | `3600` | Cuánto vive fresco un descriptor sincronizado. Entre 1 y 86400. Pasada la caducidad, el descriptor deja de servirse aunque esté aprobado. |
| `max_pages` | `10` | Cuántas páginas lee una corrida. Entre 1 y 1000. |
| `page_limit` | `30` | Cuántos registros trae una página. Entre 1 y 100. |

`[mcp.mirror.upstream]` declara el upstream que se lee, con la **misma forma** que un upstream de proxy:

| Clave | Por defecto | Qué hace |
| --- | --- | --- |
| `id` | — | Identificador del upstream. Aparece en la procedencia de cada descriptor. |
| `url` | — | La base del upstream. |
| `scopes` | — | Los prefijos de camino que se pueden pedir. |
| `credential_ref` | ninguna | Referencia a la credencial del upstream (`env:NOMBRE`). La resuelve el despliegue; no se escribe en el catálogo ni en el documento sincronizado. |
| `redirects.max` | — | Cuántas redirecciones se siguen. |
| `redirects.cross_origin` | `false` | Si se permite una redirección a otro origen. |
| `max_bytes` | — | El tope de bytes de una respuesta, si el espejo lo estrecha. |
| `require_checksum` | `false` | Si el upstream tiene que declarar el checksum de lo que envía. |

El upstream del espejo lo juzga la **misma** política de egress que el de un repositorio proxy: el anfitrión tiene que estar en `[proxy].allowed_hosts` y lo pedido tiene que caer en las `scopes`. Una dirección que venga **dentro de un descriptor** no decide a dónde va el servicio.

Ejemplo:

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

El espejo se documenta en [`mcp-registry.md`](mcp-registry.md) y el contrato del upstream, medido, en [`mcp-registry-upstream.md`](mcp-registry-upstream.md).

### 5.13 `[resources]`

La clave `resources` declara los **recursos reales** en los que vive la
réplica (HSP-403): la afirmación del contenedor contra la que se comprueba el
presupuesto conjunto. Sin esta tabla no hay nada que comprobar: el
despliegue no hizo ninguna afirmación sobre su contenedor, y el arranque no
la inventa.

Lo que el presupuesto **no cuenta** queda **declarado fuera del límite** (el
margen descubierto): las ventanas de lectura del SDK y de la capa TLS por
conexión, los búferes de enmarcado de hyper por conexión, la sobrecarga y
fragmentación del asignador, el registro de veredictos de validación y las
pilas de tareas del runtime. Ese margen declarado son 64 MiB
(`THE_DECLARED_UNBUDGETED_MARGIN_BYTES`) y el arranque lo nombra.

| Clave | Por defecto | Variable de entorno | Qué hace |
| --- | --- | --- | --- |
| `resources.limits.memory_bytes` | ausente | `HODEI_RESOURCES__LIMITS__MEMORY_BYTES` | La memoria que el contenedor da a esta réplica, en bytes. Si se declara, el presupuesto conjunto (`max_in_flight_bytes`) más el margen descubierto declarado (64 MiB) tiene que caber dentro; un presupuesto que se come el contenedor entero pasa hambre a todo lo que el presupuesto no puede nombrar, y el rechazo dice los dos números. |

### 5.14 `[console]`

La consola de un despliegue se sirve solo cuando esta sección declara un
directorio de build con su `index.html`; sin directorio no hay consola y el
arranque no la inventa. Un fichero que viva fuera del directorio declarado no
es parte de la consola: la resolución del directorio lo deja fuera.

| Clave | Por defecto | Qué hace |
| --- | --- | --- |
| `console.root` | vacío | Directorio del build de la consola. Vacío o ausente: no se sirve consola. Debe existir, ser un directorio y contener su `index.html`; si no, el arranque falla nombrando el directorio que falta. |
| `console.api_base_url` | vacío | La dirección de la API que el navegador de la consola llama. |
| `console.base_path` | vacío | El prefijo bajo el que se sirve la consola. Debe empezar por `/`, no puede empezar por `//`, ni contener `\`, caracteres de control ni segmentos `.` o `..`; un prefijo inválido hace fallar el arranque nombrándolo. |

## 6. Perfiles: laboratorio frente a producción

| Aspecto | Laboratorio | Producción |
| --- | --- | --- |
| Para qué sirve | Probar en una máquina propia, [`quickstart.md`](quickstart.md) | Servicio al que se conectan clientes reales |
| Escucha | `127.0.0.1` (lo fija el script con `HODEI_SERVER__HOST`) | `0.0.0.0` detrás de un proxy inverso con TLS |
| TLS | Ninguno: HTTP sobre `127.0.0.1` | **TLS obligatorio y terminado fuera del servicio** (ver abajo) |
| Secreto JWT | Aleatorio y efímero (`openssl rand`), vive en el directorio temporal del laboratorio y por variable de entorno | Gestionado por quien despliega; mejor `auth_jwks_path` que un secreto compartido |
| Clave de firma APT/RPM | Efímera (se genera en cada arranque) | `HODEI_METADATA_SIGNER_ARMOR` persistente |
| Datos | Directorio temporal que se borra | Volumen persistente con copias de seguridad |
| Perfil de configuración | Perfil que genera `scripts/community-quickstart.sh` + variables | `config/dgraph.toml` + variables o secretos montados |

### 6.1 TLS

**El servicio no termina TLS**: `src/main.rs` enlaza un `TcpListener` y sirve
HTTP en claro. En producción:

1. Pon delante un proxy inverso (o un balanceador) que termine TLS.
2. Declara su dirección en `public_url.trusted_proxies` para que se atiendan
   sus cabeceras `Forwarded`, y la URL pública con esquema `https` en
   `public_url.public_base_url`. Sin proxys declarados el servicio ignora las
   cabeceras reenviadas.
3. Hacia el almacén de objetos, deja `content.s3.tls = true` (el valor por
   defecto). `tls = false` envía las credenciales del SDK en claro y solo es
   aceptable contra un almacén local de pruebas, como el `127.0.0.1:4566` de
   los ejemplos de la sección 4.
4. Los clientes de paquetes usan siempre URL `https://` en producción; no
   desactives la verificación de certificados ni de firmas en ningún cliente
   (ver [`ecosystems.md`](ecosystems.md)).

### 6.2 Secretos

- **Nunca en un fichero versionado.** `dgraph.toml` no
  lleva secretos, y `scripts/community-quickstart.sh` comprueba que el perfil
  de producción no declare `auth_jwt_secret`.
- Pasa `auth_jwt_secret` con `HODEI_SECURITY__AUTH_JWT_SECRET`, o monta un
  JWKS y apunta `auth_jwks_path` a él (`HODEI_SECURITY__AUTH_JWKS_PATH`).
- La clave que firma las URLs del mirror de Terraform (sección 5.9) se genera
  con `openssl rand -hex 32` y se entrega por `secret_file` o `secret_env`;
  jamás se escribe en un TOML ni se reutiliza el secreto JWT.
- Las credenciales de S3 y de upstreams de proxy no van en el TOML: vienen de
  la cadena del SDK y de variables nombradas en `proxy.allowed_credentials`.
- El texto de los errores de arranque pasa por `redact_secrets`, que sustituye
  por `[REDACTED]` lo que parezca un secreto; no dependas de ello para guardar
  un secreto en un fichero que se comparta.

### 6.3 Lista de comprobación de producción

- [ ] El proxy inverso termina TLS y `public_url.*` lo declara.
- [ ] `security.admin_api_enabled`, `raw_api_enabled`, `oci_api_enabled` e
      `investigation_api_enabled` solo están a `true` si el paquete Cedar
      declara las acciones que cada superficie pide.
- [ ] El bloque de autenticación está completo (sección 5.1).
- [ ] `security.cors_allowed_origins` lista orígenes explícitos o está vacía.
- [ ] `HODEI_METADATA_SIGNER_ARMOR` está definida si se sirve APT o RPM.
- [ ] `[signing]` tiene al menos una clave (mismo anillo en todas las réplicas)
      si se sirve el mirror de providers de Terraform (sección 5.9).
- [ ] El Alpha de Dgraph (`[graph]`) y el bucket S3 son accesibles, con la
      contraseña ACL en `HODEI_GRAPH__CREDENTIALS__PASSWORD` y los datos de
      ambos en volúmenes persistentes con copia. El servicio no guarda estado
      local en el perfil de grafo.
- [ ] Existe una copia de seguridad verificada (ver [`operations.md`](operations.md)).

## 7. Documentos relacionados

- [`quickstart.md`](quickstart.md): el camino de laboratorio, de punta a punta.
- [`ecosystems.md`](ecosystems.md): recetas por ecosistema y política de upstream.
- [`operations.md`](operations.md): verificación de releases, copia y restauración, rotación de claves.
- [`release-notes-template.md`](release-notes-template.md): plantilla de notas de versión.
