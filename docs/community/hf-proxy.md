# Hugging Face: proxy de modelos (revisiones y descarga offline)

Este documento describe el **proxy de modelos** que sirve Hodei Artifacts
contra un hub de Hugging Face aguas arriba. Es el incremento de HSP-368 sobre
la superficie *read-only seeded* que ya existía (HSP-218): el contenido
sembrado por el operador se sigue leyendo igual, y ahora hay además un
repositorio **creable** que resuelve modelos contra un upstream declarado.

La modalidad **hosted** de `hf` —la que **publica** modelos con el cliente
real— tiene su propio documento: [`hf-hosted.md`](hf-hosted.md).

> **Alcance exacto.** Lo que se proxya son **modelos**: su documento de
> revisión y sus ficheros. **No** se proxyan *datasets*, *spaces*, inferencia,
> ni el protocolo Git/LFS/Xet. No es un Hub completo y no se promete que lo
> sea.

---

## 1. Qué es una modality y por qué la revisión se fija

El hub real tiene revisiones **móviles**: `main` es un nombre que el upstream
republica. Un proxy que sirve ese nombre tal cual sirve algo que se mueve
mientras el cliente lo descarga.

Hodei hace dos cosas distintas con la revisión:

1. **La revisión móvil se fija a un commit.** Cuando el cliente pide
   `revision/main`, el proxy pregunta al upstream, lee el documento de
   revisión que devuelve y **sirve ese documento declarando el `commit`** al
   que `main` resolvió (40 hexadecimales). El cliente real
   (`huggingface_hub`) descarga después **ese commit**, no el nombre. El
   nombre se queda en un peldaño de la escalera; el commit es el contenido.
2. **Los bytes se nombran por su sha256.** El upstream identifica sus
   blobs por el *git id* (un sha1) cuando el fichero es pequeño, y por un
   **sha256** cuando está en LFS. Solo el segundo es un digest de contenido
   que este catálogo puede comprobar, así que el `ETag`/`X-Linked-Etag` que
   Hodei sirve es **siempre** el sha256 que calculó sobre los bytes que
   guardó, y el sha256 que declara el upstream se usa para **verificar** esos
   bytes cuando existe.

Consecuencia práctica: dos revisiones del mismo fichero son dos contenidos
distintos, y por eso la ruta interna del blob lleva el commit
(`{owner}/{name}/file/{commit}/{filename}`) y la URL que ve el cliente lleva
commit **y** digest.

---

## 2. Superficie HTTP

Vive en `/hf/{repository}/...`, con el dialecto que fija el cliente real
(`huggingface_hub` 1.x):

| Ruta | Método | Qué hace |
| --- | --- | --- |
| `/hf/{repo}/api/models/{owner}/{name}/revision/{rev}` | `GET` | Documento de revisión. `sha` es el **commit** al que resolvió `{rev}`. |
| `/hf/{repo}/{owner}/{name}/resolve/{rev}/{fichero}` | `HEAD` | `302` con `X-Repo-Commit`, `X-Linked-Etag` (el sha256, entre comillas), `X-Linked-Size` y una `Location` **relativa**. |
| `/hf/{repo}/{owner}/{name}/resolve/{rev}/{fichero}` | `GET` | Los mismos bytes que la `Location`. |
| `/hf/{repo}/cdn-lfs/{owner}/{name}/{commit}/{sha256}/{fichero}` | `HEAD`/`GET` | Los bytes del blob, con `ETag`, `Content-Length` y `Accept-Ranges`. Un `Range` se responde con `206` y su `Content-Range`. |

La `Location` es siempre una **ruta** de esta misma superficie: el cliente
nunca ve la dirección del CDN al que redirige el upstream, porque esa
redirección se sigue **aquí**, bajo la política de egreso del servicio.

El proxy **no escribe**: `PUT`/`POST` se responden con `405`.

---

## 3. Configuración del repositorio

El repositorio se crea como cualquier otro, en el formato `hf` y en la
modalidad `proxy`:

```bash
curl -sS -X POST "http://127.0.0.1:${PORT}/api/v1/catalog/repositories" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "hf-proxy",
    "format": "hf",
    "mode": "proxy",
    "settings": {
      "proxy": {
        "upstream": {
          "id": "hub",
          "url": "https://huggingface.co/",
          "scopes": ["mi-organizacion/"],
          "credential_ref": "env:HF_UPSTREAM_TOKEN",
          "redirects": { "max": 3, "cross_origin": true }
        },
        "cache": { "ttl": { "metadata_secs": 300 }, "negative_secs": 30 }
      }
    }
  }'
```

### `scopes`: el límite es el **owner**

Los `scopes` son prefijos de la ruta interna, y la ruta interna empieza por
el owner del modelo. Por eso un scope es un prefijo de owner:

- `"mi-organizacion/"` → solo los modelos de `mi-organizacion`.
- `"mi-organizacion/"` **no** habilita `mi-organizacion-2/`: el prefijo es por
  segmento.

Un modelo fuera del scope se responde con `404` **sin preguntar al
upstream**.

### `credential_ref`: la credencial del upstream, por referencia

`credential_ref` es una **referencia** (`env:NOMBRE`), nunca el secreto. La
credencial viaja como `Bearer` **solo al origen del upstream**:

- si el upstream redirige a otro origen (su CDN), ese otro origen **no**
  recibe la credencial;
- la redirección solo se sigue si `redirects.cross_origin` lo permite **y**
  el destino está en la lista de egreso del despliegue
  (`HODEI_PROXY__ALLOWED_HOSTS`).

La lista de credenciales permitidas por el despliegue
(`HODEI_PROXY__ALLOWED_CREDENTIALS`) es lo que autoriza que una variable de
entorno pueda usarse como credencial: sin ese permiso, el proxy falla en
cerrado antes de hacer ninguna petición.

### `cache`: la revisión y los bytes no se tratan igual

| Ruta | Tipo | Por qué |
| --- | --- | --- |
| `{owner}/{name}/revision/main` | metadata | el upstream la republica cuando la rama se mueve |
| `{owner}/{name}/revision/{commit}` | content | un commit no se mueve |
| `{owner}/{name}/file/{commit}/{fichero}` | content | los bytes de un commit son inmutables |

Antes de responder con éxito al documento de revisión, el proxy resuelve y
verifica **todos** los ficheros anunciados para el commit, tanto si se pidió
`main` como el commit. La primera consulta puede descargar el modelo completo;
los ficheros se procesan secuencialmente y la comprobación del CAS usa bloques
acotados. Si falta o falla alguno, no se devuelve el documento como válido.
Cada consulta vuelve a comprobar el contenido disponible y las políticas de
confianza; no se guarda una marca permanente de completitud. Esto implica
volver a leer y calcular el digest de todos los archivos también en consultas
sucesivas: no solo en la primera. En offline se aprovecha la comprobación que
ya hace la resolución y no se repite por archivo.

La verificación de revisiones admite por proceso como máximo el valor de
`HODEI_PROXY__MAX_CONCURRENT` (por defecto 8); cuando está ocupado responde
`503` para que el cliente reintente. Este límite es independiente del límite
existente de descargas simultáneas, aunque usa el mismo valor de configuración.
`HODEI_PROXY__MAX_BYTES` limita cada descarga, no el tamaño total de un modelo;
no hay límite específico del número de archivos ni de bytes totales por
revisión. La lectura de cada bloque CAS usa hasta 1 MiB, pero el documento de
revisión se carga y analiza entero y no se ha medido un límite global de RSS.

La garantía cubre únicamente los archivos que **anuncia el upstream**: el
proxy rechaza un documento sin `siblings`, pero no prueba que la lista
recibida, incluso vacía, sea una enumeración completa del commit real. El
documento y los bytes sin digest declarado se
aceptan dentro de la frontera de confianza del upstream, sin verificar el
árbol Git del commit.

Con `cache.offline = true` el proxy sirve **solo** lo que ya tiene y tiene
recibo que lo respalda, y cualquier otra ruta falla con un `503` explícito:
no hay salida a la red.

---

## 4. Receta con el cliente real

```bash
# El endpoint privado, con el token de Hodei como credencial del cliente.
export HF_ENDPOINT="http://127.0.0.1:${PORT}/hf/hf-proxy"
export HF_TOKEN="${HODEI_TOKEN}"
export HF_HUB_DISABLE_XET=1

# Descargar el modelo entero (el cliente resuelve la revisión y los ficheros).
hf download mi-organizacion/mi-modelo

# Descargar un solo fichero.
hf download mi-organizacion/mi-modelo config.json --quiet
```

El cliente deja el modelo en su caché (`HF_HOME/hub/models--<owner>--<name>`),
con el **commit** como nombre de la instantánea, que es la prueba de que la
revisión móvil quedó fijada.

> El cliente `huggingface_hub` 1.x es el acreditado: es el que habla el
> dialecto (revisión, `302` con `Location` relativa, `X-Linked-*`). Con
> `huggingface_hub` 2.x el dialecto puede cambiar; la suite
> `tests/hsp368_hf_proxy.rs` exige la serie 1.x y **falla** si no la
> encuentra.

---

## 5. Lo que el proxy se niega a hacer

| Situación | Respuesta |
| --- | --- |
| Redirección a otro origen sin `cross_origin` | `502`, y el upstream no se nombra en la respuesta |
| Redirección a una red que el egreso no permite (por ejemplo la dirección de metadatos de la nube) | `502`, sin nombrar la dirección |
| Modelo fuera de los `scopes` | `404`, y el upstream no se pregunta |
| El upstream exige la credencial y el repositorio no la declara | `502`, sin reproducir el desafío del upstream |
| El sha256 que declara el upstream no es el de los bytes | `502` (el contenido queda retenido y **no** se publica) |
| El tamaño que declara el upstream no es el de los bytes | `502` (no se sirve una revisión incompleta) |
| Documento de revisión que no nombra un commit o cuyos ficheros | `502` (no se sirve un documento a medias) |
| `PUT`/`POST` sobre un proxy | `405` |

En ningún caso la respuesta lleva el token del cliente, la credencial del
upstream, la dirección del upstream ni la de su CDN.

---

## 6. Qué está acreditado y qué no

| Formato | Modalidad | Dialecto | Acreditación | Suite |
| --- | --- | --- | --- | --- |
| `hf` | `proxy` | `hf-hub-proxy` | cliente nativo (`hf`) | `tests/hsp368_hf_proxy.rs` |
| `hf` | `hosted` | `hf-hub-hosted` | cliente nativo (`hf`) | `tests/hsp369_hf_hosted_client.rs` |
| `hf` | `group` | `hf-group-unsupported` | no acreditada | — |

El hub *seeded* (HSP-218) **sigue funcionando**: es la superficie de lectura
del contenido que el operador siembra. Desde HSP-369 la modalidad `hosted` de
`hf` **también** ingiere modelos con el cliente real, y lo publica bajo el
mismo dialecto (ver [`hf-hosted.md`](hf-hosted.md)); la tabla de capacidades
lo dice out loud: `hf` se ofrece con `["hosted", "proxy"]`.

Tampoco se declara el `group` de `hf`: componer una resolución entre miembros
no está probado con el cliente real.

---

## 7. Verificación

```bash
# Dgraph real (el perfil de grafo necesita un alpha con ACL).
export HODEI_GRAPH_IT_ENDPOINT=127.0.0.1:<grpc>
export HODEI_GRAPH_IT_ADMIN=127.0.0.1:<http>
export HODEI_GRAPH_IT_USER=groot
export HODEI_GRAPH_IT_PASSWORD=password
export HODEI_REQUIRE_IT=1

# El cliente real, en su propio venv.
export HF_BIN=/var/mnt/DiscoAgentic/venv-hsp368/bin/hf

cargo test --test hsp368_hf_proxy -- --test-threads=1
```

La suite levanta un hub de laboratorio (que habla el dialecto del upstream
real: documento de revisión con el tamaño y el sha256 de cada fichero, `302`
a un CDN en otro origen, bytes en el CDN) y mide:

- la descarga real del modelo con `hf` (bytes instalados = sha256 declarado),
- el `HEAD`, el `Range` (`206` con su `Content-Range`) y el `ETag`,
- la segunda descarga con **cliente limpio** y **sin egreso** (upstream
  apagado y `cache.offline`): sale de la caché del proxy,
- y los negativos de la tabla de la sección 5.
