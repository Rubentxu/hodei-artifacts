# Hugging Face hosted de modelos: el contrato medido de la ingesta

Este documento dice **qué pide el cliente real** a la superficie de Hodei
cuando publica un modelo, y **qué tiene que servir Hodei** para que la
publicación y la descarga funcionen contra la API de Hodei.

No es una hipótesis: cada ruta, cabecera y cuerpo de este documento sale de
**transcribir la transacción** del cliente `hf` (`huggingface_hub` 1.2.3)
contra un servidor de eco mínimo. La transcripción completa está al final, y
la evidencia de la corrida está en
[`evidence/hf-hosted-contract-hsp369.txt`](../../evidence/hf-hosted-contract-hsp369.txt).

> **El cliente es la autoridad.** `huggingface_hub` 1.2.3 fija el dialecto.
> Lo que no aparece en esta transcripción no se implementa: la superficie
> devuelve `405` para lo que no esté aquí, como hasta ahora.

---

## 1. Cómo se midió

- **Cliente**: `/var/mnt/DiscoAgentic/tools/hf-toolchain/bin/hf`, que es
  `huggingface_hub` **1.2.3** sobre Python 3.14. En la máquina hay también
  `hf_xet` **1.8.0**, y por eso **todas** las corridas son con Xet
  **disponible**: el caso por defecto del cliente real.
- **Servidor de eco**: un `http.server` mínimo que registra método, camino,
  cabeceras y cuerpo de cada petición, y que responde lo mínimo para que el
  cliente avance. No es Hodei: sirve para **ver qué pide el cliente**.
- **Endpoint**: `HF_ENDPOINT=http://127.0.0.1:<puerto>/hf/hf-hosted`, el
  mismo prefijo que usa la superficie real.
- **Aislamiento**: cada corrida usa su propio `HF_HOME` y su propio `HOME`,
  recién creados, y una caché de cliente vacía. Nada se lee ni se escribe
  fuera del directorio de trabajo.
- **El arnés está versionado**: [`uat/hf-contract/`](../../uat/hf-contract/) con
  el servidor de eco, el guion de las seis corridas y el generador de las
  tablas de este documento, de modo que la medición es reproducible
  (`./uat/hf-contract/measure.sh`).

### 1.1 La regla de la evidencia

Un `exit 0` del cliente **no** es evidencia. La evidencia de una descarga son
**las dos** cosas:

1. el `sha256` de lo instalado en la caché del cliente es el `sha256` de lo
   publicado, y
2. el `GET` de los bytes aparece en la transcripción.

Durante la medición, una corrida dio `exit 0` instalando ficheros de **0
bytes** y sin un solo `GET` en la transcripción: el cliente instalaba un
fichero vacío y lo daba por bueno. La causa fue un defecto del servidor de eco
(declaraba `X-Linked-Size: 0`), pero el hecho **del cliente** es real y está
en su código (`file_download.py`, `http_get`): si el tamaño declarado coincide
con lo ya descargado, el cliente **no pide los bytes y devuelve éxito**. Por
eso una superficie de Hodei nunca puede declarar un tamaño que no sea el del
contenido que sirve.

---

## 2. La transacción de publicación

`hf upload` recorre, en este orden y con estas rutas:

```
POST /api/repos/create
POST /api/models/{owner}/{name}/preupload/{revision}
POST /{owner}/{name}.git/info/lfs/objects/batch      (solo ficheros LFS)
PUT  {url de subida}                                  (uno por fichero)
POST {url de verificacion}                            (uno por fichero)
POST /api/models/{owner}/{name}/commit/{revision}
```

### 2.1 `POST /api/repos/create`

El cuerpo es el nombre y la organización, y el tipo:

```json
{"name": "echo-model", "organization": "hodei", "type": "model"}
```

La respuesta debe llevar una `url` **que empiece por el `HF_ENDPOINT`**: el
cliente la recorta contra su propio endpoint para leer `namespace/name`, y
una `url` que no lo empiece hace fallar la llamada con
`ValueError: Unable to retrieve user and repo ID from the passed HF ID`.

```json
{"url": "http://127.0.0.1:49687/hf/hf-hosted/hodei/echo-model"}
```

`hf upload` llama a `create_repo` con `exist_ok=True` **siempre**, antes de
subir: un `409` con el repositorio ya existente se tolera, así que la
superficie debe tratar "ya existe" como un éxito.

### 2.2 `POST /api/models/{owner}/{name}/preupload/{revision}`

El cliente envía, **por fichero**, el path, el tamaño y una **muestra** de los
primeros 512 bytes en base64:

```json
{"files": [{"path": "config.json", "sample": "ewogICJtb2RlbF90eXBlIjogImJlcnQiCn0K", "size": 27}]}
```

La respuesta dice, **por fichero**, en qué modo se sube:

```json
{"files": [{"path": "config.json", "uploadMode": "lfs", "shouldIgnore": false}]}
```

`uploadMode` vale `lfs` o `regular`. **El umbral entre los dos lo decide el
servidor**: el cliente no trae ninguno. En `huggingface_hub` 1.2.3 **no
existe** un `sampleBytes` (la búsqueda en todo el paquete no devuelve nada);
el `sample` solo se **envía**, y el modo lo elige quien responde. La única
excepción del cliente es forzar `regular` cuando el fichero tiene tamaño `0`.

### 2.3 `POST /{owner}/{name}.git/info/lfs/objects/batch`

Solo se llama para los ficheros en modo `lfs`. El cuerpo es el del protocolo
LFS, y lo relevante es la lista de transferencias:

```json
{"operation": "upload", "transfers": ["basic", "multipart", "xet"],
 "objects": [{"oid": "<sha256>", "size": 27}], "hash_algo": "sha256",
 "ref": {"name": "main"}}
```

**El servidor elige el modo de transferencia.** La respuesta lleva un
`transfer` y, por objeto, las acciones:

```json
{"objects": [{"oid": "<sha256>", "size": 27,
              "actions": {"upload": {"href": "<url de subida>", "header": {}},
                          "verify": {"href": "<url de verificacion>"}}}],
 "transfer": "basic"}
```

- `transfer: "basic"` → el cliente sube el fichero entero en **un** `PUT`.
- Sin `chunk_size` en el `header` de la acción `upload`, el cliente **no**
  parte el fichero: un fichero de **32 MiB** se subió en un único `PUT` de
  33554432 bytes. Medido, no supuesto.
- Con `chunk_size`, el cliente usaría `multipart` y haría un `PUT` por parte.
  **Hodei no lo usa** (ver el límite declarado en la sección 5).

### 2.4 `PUT {url de subida}` — sin `Authorization`

**El hecho más importante de la medición.** La subida de los bytes la hace
`http_backoff("PUT", upload_url, data=fileobj)`, que **no** pasa las
cabeceras del hub: la petición sale con

```
user-agent: python-httpx/0.29.0
accept: */*
content-length: 300000
```

y **sin `authorization`**. En el hub real la `href` es una URL prefirmada de
S3, y por eso no lleva credencial. En Hodei la URL de subida **es** la
credencial, y por eso tiene que estar ligada a una cuenta, un repositorio, un
modelo, un path y un contenido (ver la sección 4).

### 2.5 `POST {url de verificacion}`

La hace el cliente con credencial, y es opcional en el protocolo:

```json
{"oid": "<sha256>", "size": 27}
```

### 2.6 `POST /api/models/{owner}/{name}/commit/{revision}`

El cuerpo es **ndjson** (`Content-Type: application/x-ndjson`): una línea
`header` y una línea por operación.

```json
{"key": "header", "value": {"summary": "publicacion-lfs", "description": ""}}
{"key": "lfsFile", "value": {"path": "config.json", "algo": "sha256", "oid": "<sha256>", "size": 27}}
```

En modo `regular`, la línea es `file` con el contenido en base64, y **el
contenido viaja dentro del commit** (medido: 400298 bytes de cuerpo para dos
ficheros de 27 y 300000 bytes).

La respuesta dice qué commit se creó:

```json
{"commitUrl": "<endpoint>/<owner>/<name>/commit/<commit>",
 "commitOid": "<commit>"}
```

El `commitOid` es lo que el cliente devuelve al usuario, y es lo que se usa
después para descargar **por commit**.

---

## 3. La transacción de lectura

`hf download` recorre:

```
GET  /api/models/{owner}/{name}/revision/{revision}
HEAD /{owner}/{name}/resolve/{revision}/{fichero}     -> 302
HEAD {Location}                                        -> 200
GET  {Location}                                        -> 200, los bytes
```

Esto es el dialecto que Hodei ya sirve en lectura (HSP-218, HSP-368), y el
cliente real lo recorre sin cambios. La **lectura por commit** es la que
prueba AC#1: `hf download hodei/echo-model --revision <commit>` resuelve el
documento de esa revisión y descarga **los mismos bytes** que se publicaron.

### 3.1 La API de árbol: una ruta que el cliente pide y este dialecto no tiene

Medido: cuando el cliente descarga **todo** el repositorio, pide

```
GET /api/models/{owner}/{name}/tree/{revision}?recursive=true&expand=false
```

El motivo está en el código del cliente (`_snapshot_download.py`): usa el
documento de revisión solo si sus `siblings` son fiables, y **no lo son** si
son nulos, están **vacíos**, o hay **más de 1000** ficheros
(`LARGE_REPO_THRESHOLD = 1000`). Un repositorio recién creado está vacío, así
que la primera descarga de un repo recién publicado pasa por el árbol.

La respuesta es una lista de objetos con `type`, `path`, `oid` y `size`, y
el cliente pagina por la cabecera `Link` con la forma de GitHub.

Esta ruta **no** la sirve hoy la superficie de Hodei, y es una de las que la
ingesta debe añadir.

---

## 4. Lo que una URL de subida tiene que ser

Como la subida no lleva credencial (sección 2.4), la URL que el servidor
devuelve en la acción `upload` **es** la autorización de esa escritura. Por
eso tiene que estar atada a:

- la **cuenta** que publica,
- el **repositorio** y el **modelo**,
- el **path** exacto dentro del modelo,
- el **contenido**: el `oid` (sha256) y el `size` que el cliente manda, de
  modo que un `PUT` con otros bytes no se acepta,
- una **caducidad corta**, y un **solo uso**: al cerrar el commit, o al
  abandonarlo, la URL deja de valer.

Es el mismo criterio que el aislamiento de cuenta del AC#2: una URL de
subida no puede escribir en otro path, ni en otro repositorio, ni en otra
cuenta, ni después de que la publicación se haya cerrado.

---

## 5. Los límites que se declaran

### 5.1 Xet: no se sirve, y se dice

El cliente **ofrece** `xet` en el batch LFS y el **servidor elige**. Medido:
con `hf_xet` instalado y sin desactivar nada, si el servidor responde
`"transfer": "xet"`, el cliente pide la **ruta de token de Xet**:

```
GET /api/models/{owner}/{name}/xet-write-token/{revision}
```

Hodei **no sirve Xet**: elige siempre `basic` en la respuesta del batch, y no
implementa `xet-write-token`. El límite es explícito y es la respuesta
legítima del AC#3: el subconjunto que Hodei habla (LFS básico, una sola
parte) cubre la publicación de modelos con el cliente real, y lo que no
cubre es la variante Xet, que este release **no** promete.

Por el mismo motivo, la variante `multipart` del protocolo LFS **no** se
sirve: el batch no lleva `chunk_size` y el cliente sube cada fichero entero
en un `PUT`.

### 5.2 El límite de 50 GB de la ruta clásica

En el cliente, `http_get` **rechaza** descargar por HTTP un fichero de más
de `MAX_HTTP_DOWNLOAD_SIZE` = **50 GB**, y lo dice: *"The file is too large to
be downloaded using the regular download method. Install `hf_xet`..."*. Como
Hodei no sirve Xet, un modelo con un fichero de más de 50 GB **no se puede
descargar** por la vía clásica que este release sirve. El límite se declara;
no se simula Xet.

### 5.3 El tamaño declarado no puede ser cero

Por la sección 1.1: si la superficie declara `X-Linked-Size: 0` para un
contenido que no está vacío, el cliente instala un fichero vacío y **da el
descarga por buena** sin pedir los bytes. La superficie nunca declara un
tamaño que no sea el del contenido.

### 5.4 El nombre de la revisión

El cliente valida `--parent-commit` con el patrón
`REGEX_COMMIT_OID = [A-Fa-f0-9]{5,40}` (`constants.py`), en hexadecimal, con
`fullmatch`. Un nombre de revisión de **64 hexadecimales** —el digest
SHA-256 con el que hoy el catálogo siembra el hosted— **no lo acepta el
cliente**: la comprobación falla en el cliente, antes de pedir nada.

El nombre de la revisión que ve el cliente (el `commitOid`, el
`X-Repo-Commit`, el nombre del snapshot en su caché) y el **sha256 con el que
el CAS direcciona cada blob** (el `oid` de LFS, el `X-Linked-Etag`) son dos
cosas distintas, y cada una queda atada a lo que nombra.

---

## 6. El resumen del contrato

| Paso | Ruta | Método | Credencial | Lo que Hodei tiene que servir |
| --- | --- | --- | --- | --- |
| Crear | `/api/repos/create` | `POST` | `Authorization` | `{"url": "<endpoint>/<owner>/<name>"}`; `409` = ya existe |
| Preupload | `/api/models/{o}/{n}/preupload/{rev}` | `POST` | `Authorization` | `uploadMode` por fichero: `lfs` o `regular` |
| Batch LFS | `/{o}/{n}.git/info/lfs/objects/batch` | `POST` | `Authorization` | `transfer: "basic"` y la acción `upload` por objeto |
| Subir | la `href` de la acción | `PUT` | **ninguna** | Los bytes, ligados a cuenta, repo, path y digest |
| Verificar | la `href` de `verify` | `POST` | `Authorization` | `200` si el digest está |
| Commit | `/api/models/{o}/{n}/commit/{rev}` | `POST` | `Authorization` | ndjson; responde `commitOid` |
| Revisión | `/api/models/{o}/{n}/revision/{rev}` | `GET` | `Authorization` | `sha` y `siblings[]` |
| Árbol | `/api/models/{o}/{n}/tree/{rev}` | `GET` | `Authorization` | Lista de `type`/`path`/`oid`/`size` |
| Resolve | `/{o}/{n}/resolve/{rev}/{fichero}` | `HEAD`/`GET` | `Authorization` | `302` con `X-Repo-Commit`, `X-Linked-Etag`, `X-Linked-Size` |
| Bytes | `/cdn-lfs/{o}/{n}/{digest}/{fichero}` | `HEAD`/`GET` | `Authorization` | Los bytes, con su `ETag` y su tamaño |

---

## 7. La transcripción

Cada corrida es independiente: caché de cliente vacía, servidor de eco
nuevo. La columna `Authorization` dice si la petición llevaba credencial.


### Creacion del repositorio

Comando: `hf repo create hodei/echo-model`

| # | Metodo | Camino | Estado | Authorization | Cuerpo |
| --- | --- | --- | --- | --- | --- |
| 2 | `POST` | `/hf/hf-hosted/api/repos/create` | 200 | si | 59 bytes |

<details><summary>Transcripcion completa de la corrida</summary>

#### #2 `POST /hf/hf-hosted/api/repos/create` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/json
content-length: 59
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"name":"echo-model","organization":"hodei","type":"model"}
```

Respuesta:

```
content-type: application/json
content-length: 63

{"url": "http://127.0.0.1:49687/hf/hf-hosted/hodei/echo-model"}
```

</details>

### Publicacion en LFS y lectura por commit

Comando: `hf upload` y `hf download --revision <commit>`

| # | Metodo | Camino | Estado | Authorization | Cuerpo |
| --- | --- | --- | --- | --- | --- |
| 2 | `POST` | `/hf/hf-hosted/api/repos/create` | 200 | si | 59 bytes |
| 3 | `POST` | `/hf/hf-hosted/api/models/hodei/echo-model/preupload/main` | 200 | si | 831 bytes |
| 4 | `POST` | `/hf/hf-hosted/hodei/echo-model.git/info/lfs/objects/batch` | 200 | si | 291 bytes |
| 5 | `PUT` | `/hf/hf-hosted/lfs/put/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5` | 200 | **no** | 27 bytes |
| 6 | `POST` | `/hf/hf-hosted/lfs/verify/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5` | 200 | si | 84 bytes |
| 7 | `PUT` | `/hf/hf-hosted/lfs/put/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f` | 200 | **no** | 300000 bytes |
| 8 | `POST` | `/hf/hf-hosted/lfs/verify/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f` | 200 | si | 88 bytes |
| 9 | `POST` | `/hf/hf-hosted/api/models/hodei/echo-model/commit/main` | 200 | si | 404 bytes |
| 10 | `GET` | `/hf/hf-hosted/api/models/hodei/echo-model/revision/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e` | 200 | si | 0 bytes |
| 11 | `HEAD` | `/hf/hf-hosted/hodei/echo-model/resolve/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e/config.json` | 302 | si | 0 bytes |
| 12 | `HEAD` | `/hf/hf-hosted/cdn-lfs/hodei/echo-model/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5/config.json` | 200 | si | 0 bytes |
| 13 | `HEAD` | `/hf/hf-hosted/hodei/echo-model/resolve/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e/model.safetensors` | 302 | si | 0 bytes |
| 14 | `HEAD` | `/hf/hf-hosted/cdn-lfs/hodei/echo-model/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f/model.safetensors` | 200 | si | 0 bytes |
| 15 | `GET` | `/hf/hf-hosted/cdn-lfs/hodei/echo-model/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5/config.json` | 200 | si | 0 bytes |
| 16 | `GET` | `/hf/hf-hosted/cdn-lfs/hodei/echo-model/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f/model.safetensors` | 200 | si | 0 bytes |

<details><summary>Transcripcion completa de la corrida</summary>

#### #2 `POST /hf/hf-hosted/api/repos/create` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/json
content-length: 59
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"name":"echo-model","organization":"hodei","type":"model"}
```

Respuesta:

```
content-type: application/json
content-length: 63

{"url": "http://127.0.0.1:45357/hf/hf-hosted/hodei/echo-model"}
```

#### #3 `POST /hf/hf-hosted/api/models/hodei/echo-model/preupload/main` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/json
content-length: 831
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"files":[{"path":"config.json","sample":"ewogICJtb2RlbF90eXBlIjogImJlcnQiCn0K","size":27},{"path":"model.safetensors","sample":"tJ5vS1aIySaBq8uHhENCd7Lzhub4crBHAvccaQ/DrjEGzyrF0BeMkOJYFaMp4eDlXIp43PB1S3XAdhM529i55/N1wY6gKt2pAIrwrdLhtDV3QsR7mZ8znf+0v8pvvcZLjZ53FRGYXD68csH5PGFX+y0ier+6keXaO5oDaV3TF7KepRhWXBsiJRsEB/Z59HWrkwxIHsZq3YjqoBrSJnm8tc0r7de/fhzxw1ElcjjucQ32pstQq/0GAQwzYnr8MBEM4y+NI9nSQADNFXZc634gOP8itG9dEEEQWdKoACFcKyTpvdrsjJ82XR/+ImKAWYxO+98zFLubbzM6drwujRSqWKDg2GvkzklbG9V9KsG8Anuk2RpIF0K8fN21a1Tk36NWXrD1mBcF88qsLSxazMSYp6XvcKKsOZ/nDmbGIzaL3jhyFnyPVFuyFujYeICXjqr6zhq7vk3zpKAy9AkvSBigAyM8NVtf1swfuQEYycGBsFfPqTZdjVC9lVXYJ3CcuPImwIg3B+MV16YsFQDvGA2kTVjaJ/z2vgPg9k70LIT6v2rTY+lXhJZgeqdLTVgbd9BCLkDcFYaMGATuO/Azq32dPWumiLq/n3TorNPSU81CxjKdnHcPFA5VhF5fIxT2nmIJ9gVbjT/zRy6Mrl94K6BGHGISrf61fEb3L1onqPpwzgA=","size":300000}]}
```

Respuesta:

```
content-type: application/json
content-length: 155

{"files": [{"path": "config.json", "uploadMode": "lfs", "shouldIgnore": false}, {"path": "model.safetensors", "uploadMode": "lfs", "shouldIgnore": false}]}
```

#### #4 `POST /hf/hf-hosted/hodei/echo-model.git/info/lfs/objects/batch` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/vnd.git-lfs+json
content-length: 291
accept: application/vnd.git-lfs+json
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"operation":"upload","transfers":["basic","multipart","xet"],"objects":[{"oid":"ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5","size":27},{"oid":"a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f","size":300000}],"hash_algo":"sha256","ref":{"name":"main"}}
```

Respuesta:

```
content-type: application/json
content-length: 804

{"objects": [{"oid": "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5", "size": 27, "actions": {"upload": {"href": "http://127.0.0.1:45357/hf/hf-hosted/lfs/put/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5", "header": {}}, "verify": {"href": "http://127.0.0.1:45357/hf/hf-hosted/lfs/verify/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"}}}, {"oid": "a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f", "size": 300000, "actions": {"upload": {"href": "http://127.0.0.1:45357/hf/hf-hosted/lfs/put/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f", "header": {}}, "verify": {"href": "http://127.0.0.1:45357/hf/hf-hosted/lfs/verify/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f"}}}], "transfer": "basic"}
```

#### #5 `PUT /hf/hf-hosted/lfs/put/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5` -> 200

Peticion:

```
content-length: 27
accept: */*
accept-encoding: gzip, deflate
user-agent: python-httpx/0.29.0
```

Cuerpo de la peticion:

```
{
  "model_type": "bert"
}

```

Respuesta:

```
content-type: application/json
content-length: 0
```

#### #6 `POST /hf/hf-hosted/lfs/verify/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/json
content-length: 84
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"oid":"ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5","size":27}
```

Respuesta:

```
content-type: application/json
content-length: 2

{}
```

#### #7 `PUT /hf/hf-hosted/lfs/put/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f` -> 200

Peticion:

```
content-length: 300000
accept: */*
accept-encoding: gzip, deflate
user-agent: python-httpx/0.29.0
```

Cuerpo de la peticion:

```
<300000 bytes binarios, sha256 a88fa538cd8bf456...>
```

Respuesta:

```
content-type: application/json
content-length: 0
```

#### #8 `POST /hf/hf-hosted/lfs/verify/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/json
content-length: 88
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"oid":"a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f","size":300000}
```

Respuesta:

```
content-type: application/json
content-length: 2

{}
```

#### #9 `POST /hf/hf-hosted/api/models/hodei/echo-model/commit/main` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/x-ndjson
content-length: 404
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"key": "header", "value": {"summary": "publicacion-lfs", "description": ""}}
{"key": "lfsFile", "value": {"path": "config.json", "algo": "sha256", "oid": "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5", "size": 27}}
{"key": "lfsFile", "value": {"path": "model.safetensors", "algo": "sha256", "oid": "a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f", "size": 300000}}

```

Respuesta:

```
content-type: application/json
content-length: 222

{"commitUrl": "http://127.0.0.1:45357/hf/hf-hosted/hodei/echo-model/commit/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e", "commitOid": "88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e"}
```

#### #10 `GET /hf/hf-hosted/api/models/hodei/echo-model/revision/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
content-type: application/json
content-length: 181

{"id": "hodei/echo-model", "sha": "88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e", "siblings": [{"rfilename": "config.json"}, {"rfilename": "model.safetensors"}]}
```

#### #11 `HEAD /hf/hf-hosted/hodei/echo-model/resolve/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e/config.json` -> 302

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: identity
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"
x-linked-size: 27
location: /hf/hf-hosted/cdn-lfs/hodei/echo-model/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5/config.json
content-length: 0
```

#### #12 `HEAD /hf/hf-hosted/cdn-lfs/hodei/echo-model/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5/config.json` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: identity
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
content-type: application/octet-stream
etag: "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"
x-linked-size: 27
content-length: 27

{
  "model_type": "bert"
}

```

#### #13 `HEAD /hf/hf-hosted/hodei/echo-model/resolve/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e/model.safetensors` -> 302

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: identity
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f"
x-linked-size: 300000
location: /hf/hf-hosted/cdn-lfs/hodei/echo-model/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f/model.safetensors
content-length: 0
```

#### #14 `HEAD /hf/hf-hosted/cdn-lfs/hodei/echo-model/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f/model.safetensors` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: identity
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
content-type: application/octet-stream
etag: "a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f"
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f"
x-linked-size: 300000
content-length: 300000

<300000 bytes binarios, sha256 a88fa538cd8bf456...>
```

#### #15 `GET /hf/hf-hosted/cdn-lfs/hodei/echo-model/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5/config.json` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
content-type: application/octet-stream
etag: "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"
x-linked-size: 27
content-length: 27

{
  "model_type": "bert"
}

```

#### #16 `GET /hf/hf-hosted/cdn-lfs/hodei/echo-model/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f/model.safetensors` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
content-type: application/octet-stream
etag: "a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f"
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f"
x-linked-size: 300000
content-length: 300000

<300000 bytes binarios, sha256 a88fa538cd8bf456...>
```

</details>

### Un fichero de 32 MiB, en una sola parte

Comando: `hf upload` y `hf download --revision <commit>`

| # | Metodo | Camino | Estado | Authorization | Cuerpo |
| --- | --- | --- | --- | --- | --- |
| 2 | `POST` | `/hf/hf-hosted/api/repos/create` | 200 | si | 57 bytes |
| 3 | `POST` | `/hf/hf-hosted/api/models/hodei/echo-big/preupload/main` | 200 | si | 833 bytes |
| 4 | `POST` | `/hf/hf-hosted/hodei/echo-big.git/info/lfs/objects/batch` | 200 | si | 293 bytes |
| 5 | `PUT` | `/hf/hf-hosted/lfs/put/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5` | 200 | **no** | 27 bytes |
| 6 | `POST` | `/hf/hf-hosted/lfs/verify/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5` | 200 | si | 84 bytes |
| 7 | `PUT` | `/hf/hf-hosted/lfs/put/29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443` | 200 | **no** | 33554432 bytes |
| 8 | `POST` | `/hf/hf-hosted/lfs/verify/29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443` | 200 | si | 90 bytes |
| 9 | `POST` | `/hf/hf-hosted/api/models/hodei/echo-big/commit/main` | 200 | si | 417 bytes |
| 10 | `GET` | `/hf/hf-hosted/api/models/hodei/echo-big/revision/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e` | 200 | si | 0 bytes |
| 11 | `HEAD` | `/hf/hf-hosted/hodei/echo-big/resolve/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e/config.json` | 302 | si | 0 bytes |
| 12 | `HEAD` | `/hf/hf-hosted/cdn-lfs/hodei/echo-big/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5/config.json` | 200 | si | 0 bytes |
| 13 | `HEAD` | `/hf/hf-hosted/hodei/echo-big/resolve/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e/model.safetensors` | 302 | si | 0 bytes |
| 14 | `HEAD` | `/hf/hf-hosted/cdn-lfs/hodei/echo-big/29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443/model.safetensors` | 200 | si | 0 bytes |
| 15 | `GET` | `/hf/hf-hosted/cdn-lfs/hodei/echo-big/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5/config.json` | 200 | si | 0 bytes |
| 16 | `GET` | `/hf/hf-hosted/cdn-lfs/hodei/echo-big/29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443/model.safetensors` | 200 | si | 0 bytes |

<details><summary>Transcripcion completa de la corrida</summary>

#### #2 `POST /hf/hf-hosted/api/repos/create` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/json
content-length: 57
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"name":"echo-big","organization":"hodei","type":"model"}
```

Respuesta:

```
content-type: application/json
content-length: 61

{"url": "http://127.0.0.1:41253/hf/hf-hosted/hodei/echo-big"}
```

#### #3 `POST /hf/hf-hosted/api/models/hodei/echo-big/preupload/main` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/json
content-length: 833
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"files":[{"path":"config.json","sample":"ewogICJtb2RlbF90eXBlIjogImJlcnQiCn0K","size":27},{"path":"model.safetensors","sample":"ktWS1V/8E3d1bJi5Dci0qbISvEX7+hU5b3yUgcds37skM8Cnk7V91uCg+x/pnN1w2iqjUz8PrgdCHLdT4Or24sNLf3qPMv5+k5iYvOn6qV0jJUcY4naq9SKeJp+Nv1DSmFnxVBq3Im1T1QE+sOMSdicHlx6VJGrdHExHT9LAv8wOwuTmLRJFRqFvk6uzjREP3WulpqiUUODL9ODx7kHOok7k2GTBcZOJJ3hUWYjg1ovqCeclNsXdhc+Zf5PcDaee/N2rfpRxreGJ782UrWvAmxNL578+xoNPhvhKO5/YRHQKSpr9W6Ini3ZAL4VywMmat1LTA8qdzDATN9fInvTqNKpyCMcyFIv3oP9dUhZ9XifWP9XiRsOcEdW3d3dNxNL1bPh+H2awBmllMKJMHUDQp6lhZjY0zmLH4MOkry9oX7MWVqZQjlLFnwxadzEdJlbQKSlGgih0XNr82PZa7UoCYzivfVZ3PHszXC/JfW8oWfrgIVdm6T4FeQeeGT3B6vwlZfakBkojVWHjZIaC6LvfVPWyixGPb8DrsQxNIkcmGj1KMnil6eNfFOsMT3FWKSlKy+3kbDeoFtz/fEyvRhyTbj5imyJgEIZC35nkd4mqTHWsW4iTlV4EP2EZrQIoiaZ66OsMDCePPL2CF4e8p0y7unuFDSTaq74J9tbHtJ7D074=","size":33554432}]}
```

Respuesta:

```
content-type: application/json
content-length: 155

{"files": [{"path": "config.json", "uploadMode": "lfs", "shouldIgnore": false}, {"path": "model.safetensors", "uploadMode": "lfs", "shouldIgnore": false}]}
```

#### #4 `POST /hf/hf-hosted/hodei/echo-big.git/info/lfs/objects/batch` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/vnd.git-lfs+json
content-length: 293
accept: application/vnd.git-lfs+json
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"operation":"upload","transfers":["basic","multipart","xet"],"objects":[{"oid":"ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5","size":27},{"oid":"29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443","size":33554432}],"hash_algo":"sha256","ref":{"name":"main"}}
```

Respuesta:

```
content-type: application/json
content-length: 806

{"objects": [{"oid": "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5", "size": 27, "actions": {"upload": {"href": "http://127.0.0.1:41253/hf/hf-hosted/lfs/put/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5", "header": {}}, "verify": {"href": "http://127.0.0.1:41253/hf/hf-hosted/lfs/verify/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"}}}, {"oid": "29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443", "size": 33554432, "actions": {"upload": {"href": "http://127.0.0.1:41253/hf/hf-hosted/lfs/put/29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443", "header": {}}, "verify": {"href": "http://127.0.0.1:41253/hf/hf-hosted/lfs/verify/29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443"}}}], "transfer": "basic"}
```

#### #5 `PUT /hf/hf-hosted/lfs/put/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5` -> 200

Peticion:

```
content-length: 27
accept: */*
accept-encoding: gzip, deflate
user-agent: python-httpx/0.29.0
```

Cuerpo de la peticion:

```
{
  "model_type": "bert"
}

```

Respuesta:

```
content-type: application/json
content-length: 0
```

#### #6 `POST /hf/hf-hosted/lfs/verify/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/json
content-length: 84
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"oid":"ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5","size":27}
```

Respuesta:

```
content-type: application/json
content-length: 2

{}
```

#### #7 `PUT /hf/hf-hosted/lfs/put/29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443` -> 200

Peticion:

```
content-length: 33554432
accept: */*
accept-encoding: gzip, deflate
user-agent: python-httpx/0.29.0
```

Cuerpo de la peticion:

```
<33554432 bytes binarios, sha256 29c7e95a7379a8be...>
```

Respuesta:

```
content-type: application/json
content-length: 0
```

#### #8 `POST /hf/hf-hosted/lfs/verify/29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/json
content-length: 90
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"oid":"29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443","size":33554432}
```

Respuesta:

```
content-type: application/json
content-length: 2

{}
```

#### #9 `POST /hf/hf-hosted/api/models/hodei/echo-big/commit/main` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/x-ndjson
content-length: 417
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"key": "header", "value": {"summary": "publicacion-fichero-grande", "description": ""}}
{"key": "lfsFile", "value": {"path": "config.json", "algo": "sha256", "oid": "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5", "size": 27}}
{"key": "lfsFile", "value": {"path": "model.safetensors", "algo": "sha256", "oid": "29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443", "size": 33554432}}

```

Respuesta:

```
content-type: application/json
content-length: 220

{"commitUrl": "http://127.0.0.1:41253/hf/hf-hosted/hodei/echo-big/commit/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e", "commitOid": "88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e"}
```

#### #10 `GET /hf/hf-hosted/api/models/hodei/echo-big/revision/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
content-type: application/json
content-length: 179

{"id": "hodei/echo-big", "sha": "88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e", "siblings": [{"rfilename": "config.json"}, {"rfilename": "model.safetensors"}]}
```

#### #11 `HEAD /hf/hf-hosted/hodei/echo-big/resolve/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e/config.json` -> 302

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: identity
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"
x-linked-size: 27
location: /hf/hf-hosted/cdn-lfs/hodei/echo-big/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5/config.json
content-length: 0
```

#### #12 `HEAD /hf/hf-hosted/cdn-lfs/hodei/echo-big/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5/config.json` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: identity
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
content-type: application/octet-stream
etag: "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"
x-linked-size: 27
content-length: 27

{
  "model_type": "bert"
}

```

#### #13 `HEAD /hf/hf-hosted/hodei/echo-big/resolve/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e/model.safetensors` -> 302

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: identity
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443"
x-linked-size: 33554432
location: /hf/hf-hosted/cdn-lfs/hodei/echo-big/29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443/model.safetensors
content-length: 0
```

#### #14 `HEAD /hf/hf-hosted/cdn-lfs/hodei/echo-big/29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443/model.safetensors` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: identity
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
content-type: application/octet-stream
etag: "29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443"
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443"
x-linked-size: 33554432
content-length: 33554432

<33554432 bytes binarios, sha256 29c7e95a7379a8be...>
```

#### #15 `GET /hf/hf-hosted/cdn-lfs/hodei/echo-big/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5/config.json` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
content-type: application/octet-stream
etag: "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"
x-linked-size: 27
content-length: 27

{
  "model_type": "bert"
}

```

#### #16 `GET /hf/hf-hosted/cdn-lfs/hodei/echo-big/29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443/model.safetensors` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
content-type: application/octet-stream
etag: "29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443"
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "29c7e95a7379a8be3f2b8fee20d0b2e70b497fd40274df9f96a2452ae8951443"
x-linked-size: 33554432
content-length: 33554432

<33554432 bytes binarios, sha256 29c7e95a7379a8be...>
```

</details>

### El modo regular: el contenido viaja en el commit

Comando: `hf upload` y `hf download --revision <commit>`

| # | Metodo | Camino | Estado | Authorization | Cuerpo |
| --- | --- | --- | --- | --- | --- |
| 2 | `POST` | `/hf/hf-hosted/api/repos/create` | 200 | si | 59 bytes |
| 3 | `POST` | `/hf/hf-hosted/api/models/hodei/echo-model/preupload/main` | 200 | si | 831 bytes |
| 4 | `POST` | `/hf/hf-hosted/api/models/hodei/echo-model/commit/main` | 200 | si | 400298 bytes |
| 5 | `GET` | `/hf/hf-hosted/api/models/hodei/echo-model/revision/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e` | 200 | si | 0 bytes |
| 6 | `HEAD` | `/hf/hf-hosted/hodei/echo-model/resolve/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e/config.json` | 302 | si | 0 bytes |
| 7 | `HEAD` | `/hf/hf-hosted/cdn-lfs/hodei/echo-model/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5/config.json` | 200 | si | 0 bytes |
| 8 | `HEAD` | `/hf/hf-hosted/hodei/echo-model/resolve/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e/model.safetensors` | 302 | si | 0 bytes |
| 9 | `HEAD` | `/hf/hf-hosted/cdn-lfs/hodei/echo-model/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f/model.safetensors` | 200 | si | 0 bytes |
| 10 | `GET` | `/hf/hf-hosted/cdn-lfs/hodei/echo-model/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5/config.json` | 200 | si | 0 bytes |
| 11 | `GET` | `/hf/hf-hosted/cdn-lfs/hodei/echo-model/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f/model.safetensors` | 200 | si | 0 bytes |

<details><summary>Transcripcion completa de la corrida</summary>

#### #2 `POST /hf/hf-hosted/api/repos/create` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/json
content-length: 59
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"name":"echo-model","organization":"hodei","type":"model"}
```

Respuesta:

```
content-type: application/json
content-length: 63

{"url": "http://127.0.0.1:39691/hf/hf-hosted/hodei/echo-model"}
```

#### #3 `POST /hf/hf-hosted/api/models/hodei/echo-model/preupload/main` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/json
content-length: 831
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"files":[{"path":"config.json","sample":"ewogICJtb2RlbF90eXBlIjogImJlcnQiCn0K","size":27},{"path":"model.safetensors","sample":"tJ5vS1aIySaBq8uHhENCd7Lzhub4crBHAvccaQ/DrjEGzyrF0BeMkOJYFaMp4eDlXIp43PB1S3XAdhM529i55/N1wY6gKt2pAIrwrdLhtDV3QsR7mZ8znf+0v8pvvcZLjZ53FRGYXD68csH5PGFX+y0ier+6keXaO5oDaV3TF7KepRhWXBsiJRsEB/Z59HWrkwxIHsZq3YjqoBrSJnm8tc0r7de/fhzxw1ElcjjucQ32pstQq/0GAQwzYnr8MBEM4y+NI9nSQADNFXZc634gOP8itG9dEEEQWdKoACFcKyTpvdrsjJ82XR/+ImKAWYxO+98zFLubbzM6drwujRSqWKDg2GvkzklbG9V9KsG8Anuk2RpIF0K8fN21a1Tk36NWXrD1mBcF88qsLSxazMSYp6XvcKKsOZ/nDmbGIzaL3jhyFnyPVFuyFujYeICXjqr6zhq7vk3zpKAy9AkvSBigAyM8NVtf1swfuQEYycGBsFfPqTZdjVC9lVXYJ3CcuPImwIg3B+MV16YsFQDvGA2kTVjaJ/z2vgPg9k70LIT6v2rTY+lXhJZgeqdLTVgbd9BCLkDcFYaMGATuO/Azq32dPWumiLq/n3TorNPSU81CxjKdnHcPFA5VhF5fIxT2nmIJ9gVbjT/zRy6Mrl94K6BGHGISrf61fEb3L1onqPpwzgA=","size":300000}]}
```

Respuesta:

```
content-type: application/json
content-length: 163

{"files": [{"path": "config.json", "uploadMode": "regular", "shouldIgnore": false}, {"path": "model.safetensors", "uploadMode": "regular", "shouldIgnore": false}]}
```

#### #4 `POST /hf/hf-hosted/api/models/hodei/echo-model/commit/main` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/x-ndjson
content-length: 400298
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"key": "header", "value": {"summary": "publicacion-regular", "description": ""}}
{"key": "file", "value": {"content": "ewogICJtb2RlbF90eXBlIjogImJlcnQiCn0K", "path": "config.json", "encoding": "base64"}}
{"key": "file", "value": {"content": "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...<recortado>
```

Respuesta:

```
content-type: application/json
content-length: 222

{"commitUrl": "http://127.0.0.1:39691/hf/hf-hosted/hodei/echo-model/commit/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e", "commitOid": "88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e"}
```

#### #5 `GET /hf/hf-hosted/api/models/hodei/echo-model/revision/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
content-type: application/json
content-length: 181

{"id": "hodei/echo-model", "sha": "88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e", "siblings": [{"rfilename": "config.json"}, {"rfilename": "model.safetensors"}]}
```

#### #6 `HEAD /hf/hf-hosted/hodei/echo-model/resolve/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e/config.json` -> 302

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: identity
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"
x-linked-size: 27
location: /hf/hf-hosted/cdn-lfs/hodei/echo-model/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5/config.json
content-length: 0
```

#### #7 `HEAD /hf/hf-hosted/cdn-lfs/hodei/echo-model/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5/config.json` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: identity
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
content-type: application/octet-stream
etag: "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"
x-linked-size: 27
content-length: 27

{
  "model_type": "bert"
}

```

#### #8 `HEAD /hf/hf-hosted/hodei/echo-model/resolve/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e/model.safetensors` -> 302

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: identity
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f"
x-linked-size: 300000
location: /hf/hf-hosted/cdn-lfs/hodei/echo-model/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f/model.safetensors
content-length: 0
```

#### #9 `HEAD /hf/hf-hosted/cdn-lfs/hodei/echo-model/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f/model.safetensors` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: identity
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
content-type: application/octet-stream
etag: "a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f"
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f"
x-linked-size: 300000
content-length: 300000

<300000 bytes binarios, sha256 a88fa538cd8bf456...>
```

#### #10 `GET /hf/hf-hosted/cdn-lfs/hodei/echo-model/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5/config.json` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
content-type: application/octet-stream
etag: "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"
x-linked-size: 27
content-length: 27

{
  "model_type": "bert"
}

```

#### #11 `GET /hf/hf-hosted/cdn-lfs/hodei/echo-model/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f/model.safetensors` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/None; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
content-type: application/octet-stream
etag: "a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f"
x-repo-commit: 88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e
x-linked-etag: "a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f"
x-linked-size: 300000
content-length: 300000

<300000 bytes binarios, sha256 a88fa538cd8bf456...>
```

</details>

### Xet desactivado en el cliente

Comando: `hf upload`

| # | Metodo | Camino | Estado | Authorization | Cuerpo |
| --- | --- | --- | --- | --- | --- |
| 2 | `POST` | `/hf/hf-hosted/api/repos/create` | 200 | si | 59 bytes |
| 3 | `POST` | `/hf/hf-hosted/api/models/hodei/echo-model/preupload/main` | 200 | si | 831 bytes |
| 4 | `POST` | `/hf/hf-hosted/hodei/echo-model.git/info/lfs/objects/batch` | 200 | si | 285 bytes |
| 5 | `PUT` | `/hf/hf-hosted/lfs/put/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5` | 200 | **no** | 27 bytes |
| 6 | `POST` | `/hf/hf-hosted/lfs/verify/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5` | 200 | si | 84 bytes |
| 7 | `PUT` | `/hf/hf-hosted/lfs/put/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f` | 200 | **no** | 300000 bytes |
| 8 | `POST` | `/hf/hf-hosted/lfs/verify/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f` | 200 | si | 88 bytes |
| 9 | `POST` | `/hf/hf-hosted/api/models/hodei/echo-model/commit/main` | 200 | si | 408 bytes |

<details><summary>Transcripcion completa de la corrida</summary>

#### #2 `POST /hf/hf-hosted/api/repos/create` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/json
content-length: 59
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"name":"echo-model","organization":"hodei","type":"model"}
```

Respuesta:

```
content-type: application/json
content-length: 63

{"url": "http://127.0.0.1:34657/hf/hf-hosted/hodei/echo-model"}
```

#### #3 `POST /hf/hf-hosted/api/models/hodei/echo-model/preupload/main` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/json
content-length: 831
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"files":[{"path":"config.json","sample":"ewogICJtb2RlbF90eXBlIjogImJlcnQiCn0K","size":27},{"path":"model.safetensors","sample":"tJ5vS1aIySaBq8uHhENCd7Lzhub4crBHAvccaQ/DrjEGzyrF0BeMkOJYFaMp4eDlXIp43PB1S3XAdhM529i55/N1wY6gKt2pAIrwrdLhtDV3QsR7mZ8znf+0v8pvvcZLjZ53FRGYXD68csH5PGFX+y0ier+6keXaO5oDaV3TF7KepRhWXBsiJRsEB/Z59HWrkwxIHsZq3YjqoBrSJnm8tc0r7de/fhzxw1ElcjjucQ32pstQq/0GAQwzYnr8MBEM4y+NI9nSQADNFXZc634gOP8itG9dEEEQWdKoACFcKyTpvdrsjJ82XR/+ImKAWYxO+98zFLubbzM6drwujRSqWKDg2GvkzklbG9V9KsG8Anuk2RpIF0K8fN21a1Tk36NWXrD1mBcF88qsLSxazMSYp6XvcKKsOZ/nDmbGIzaL3jhyFnyPVFuyFujYeICXjqr6zhq7vk3zpKAy9AkvSBigAyM8NVtf1swfuQEYycGBsFfPqTZdjVC9lVXYJ3CcuPImwIg3B+MV16YsFQDvGA2kTVjaJ/z2vgPg9k70LIT6v2rTY+lXhJZgeqdLTVgbd9BCLkDcFYaMGATuO/Azq32dPWumiLq/n3TorNPSU81CxjKdnHcPFA5VhF5fIxT2nmIJ9gVbjT/zRy6Mrl94K6BGHGISrf61fEb3L1onqPpwzgA=","size":300000}]}
```

Respuesta:

```
content-type: application/json
content-length: 155

{"files": [{"path": "config.json", "uploadMode": "lfs", "shouldIgnore": false}, {"path": "model.safetensors", "uploadMode": "lfs", "shouldIgnore": false}]}
```

#### #4 `POST /hf/hf-hosted/hodei/echo-model.git/info/lfs/objects/batch` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/vnd.git-lfs+json
content-length: 285
accept: application/vnd.git-lfs+json
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"operation":"upload","transfers":["basic","multipart"],"objects":[{"oid":"ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5","size":27},{"oid":"a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f","size":300000}],"hash_algo":"sha256","ref":{"name":"main"}}
```

Respuesta:

```
content-type: application/json
content-length: 804

{"objects": [{"oid": "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5", "size": 27, "actions": {"upload": {"href": "http://127.0.0.1:34657/hf/hf-hosted/lfs/put/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5", "header": {}}, "verify": {"href": "http://127.0.0.1:34657/hf/hf-hosted/lfs/verify/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"}}}, {"oid": "a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f", "size": 300000, "actions": {"upload": {"href": "http://127.0.0.1:34657/hf/hf-hosted/lfs/put/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f", "header": {}}, "verify": {"href": "http://127.0.0.1:34657/hf/hf-hosted/lfs/verify/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f"}}}], "transfer": "basic"}
```

#### #5 `PUT /hf/hf-hosted/lfs/put/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5` -> 200

Peticion:

```
content-length: 27
accept: */*
accept-encoding: gzip, deflate
user-agent: python-httpx/0.29.0
```

Cuerpo de la peticion:

```
{
  "model_type": "bert"
}

```

Respuesta:

```
content-type: application/json
content-length: 0
```

#### #6 `POST /hf/hf-hosted/lfs/verify/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/json
content-length: 84
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"oid":"ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5","size":27}
```

Respuesta:

```
content-type: application/json
content-length: 2

{}
```

#### #7 `PUT /hf/hf-hosted/lfs/put/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f` -> 200

Peticion:

```
content-length: 300000
accept: */*
accept-encoding: gzip, deflate
user-agent: python-httpx/0.29.0
```

Cuerpo de la peticion:

```
<300000 bytes binarios, sha256 a88fa538cd8bf456...>
```

Respuesta:

```
content-type: application/json
content-length: 0
```

#### #8 `POST /hf/hf-hosted/lfs/verify/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/json
content-length: 88
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"oid":"a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f","size":300000}
```

Respuesta:

```
content-type: application/json
content-length: 2

{}
```

#### #9 `POST /hf/hf-hosted/api/models/hodei/echo-model/commit/main` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/x-ndjson
content-length: 408
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"key": "header", "value": {"summary": "publicacion-sin-xet", "description": ""}}
{"key": "lfsFile", "value": {"path": "config.json", "algo": "sha256", "oid": "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5", "size": 27}}
{"key": "lfsFile", "value": {"path": "model.safetensors", "algo": "sha256", "oid": "a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f", "size": 300000}}

```

Respuesta:

```
content-type: application/json
content-length: 222

{"commitUrl": "http://127.0.0.1:34657/hf/hf-hosted/hodei/echo-model/commit/88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e", "commitOid": "88c1b5f5ccfcd9137cb5cb958a8480700355b718d41a41a0c5693627f99cdf3e"}
```

</details>

### El servidor elige `xet`

Comando: `hf upload`

| # | Metodo | Camino | Estado | Authorization | Cuerpo |
| --- | --- | --- | --- | --- | --- |
| 2 | `POST` | `/hf/hf-hosted/api/repos/create` | 200 | si | 59 bytes |
| 3 | `POST` | `/hf/hf-hosted/api/models/hodei/echo-model/preupload/main` | 200 | si | 831 bytes |
| 4 | `POST` | `/hf/hf-hosted/hodei/echo-model.git/info/lfs/objects/batch` | 200 | si | 291 bytes |
| 5 | `GET` | `/hf/hf-hosted/api/models/hodei/echo-model/xet-write-token/main` | 404 | si | 0 bytes |

<details><summary>Transcripcion completa de la corrida</summary>

#### #2 `POST /hf/hf-hosted/api/repos/create` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/json
content-length: 59
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"name":"echo-model","organization":"hodei","type":"model"}
```

Respuesta:

```
content-type: application/json
content-length: 63

{"url": "http://127.0.0.1:40097/hf/hf-hosted/hodei/echo-model"}
```

#### #3 `POST /hf/hf-hosted/api/models/hodei/echo-model/preupload/main` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/json
content-length: 831
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"files":[{"path":"config.json","sample":"ewogICJtb2RlbF90eXBlIjogImJlcnQiCn0K","size":27},{"path":"model.safetensors","sample":"tJ5vS1aIySaBq8uHhENCd7Lzhub4crBHAvccaQ/DrjEGzyrF0BeMkOJYFaMp4eDlXIp43PB1S3XAdhM529i55/N1wY6gKt2pAIrwrdLhtDV3QsR7mZ8znf+0v8pvvcZLjZ53FRGYXD68csH5PGFX+y0ier+6keXaO5oDaV3TF7KepRhWXBsiJRsEB/Z59HWrkwxIHsZq3YjqoBrSJnm8tc0r7de/fhzxw1ElcjjucQ32pstQq/0GAQwzYnr8MBEM4y+NI9nSQADNFXZc634gOP8itG9dEEEQWdKoACFcKyTpvdrsjJ82XR/+ImKAWYxO+98zFLubbzM6drwujRSqWKDg2GvkzklbG9V9KsG8Anuk2RpIF0K8fN21a1Tk36NWXrD1mBcF88qsLSxazMSYp6XvcKKsOZ/nDmbGIzaL3jhyFnyPVFuyFujYeICXjqr6zhq7vk3zpKAy9AkvSBigAyM8NVtf1swfuQEYycGBsFfPqTZdjVC9lVXYJ3CcuPImwIg3B+MV16YsFQDvGA2kTVjaJ/z2vgPg9k70LIT6v2rTY+lXhJZgeqdLTVgbd9BCLkDcFYaMGATuO/Azq32dPWumiLq/n3TorNPSU81CxjKdnHcPFA5VhF5fIxT2nmIJ9gVbjT/zRy6Mrl94K6BGHGISrf61fEb3L1onqPpwzgA=","size":300000}]}
```

Respuesta:

```
content-type: application/json
content-length: 155

{"files": [{"path": "config.json", "uploadMode": "lfs", "shouldIgnore": false}, {"path": "model.safetensors", "uploadMode": "lfs", "shouldIgnore": false}]}
```

#### #4 `POST /hf/hf-hosted/hodei/echo-model.git/info/lfs/objects/batch` -> 200

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
content-type: application/vnd.git-lfs+json
content-length: 291
accept: application/vnd.git-lfs+json
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Cuerpo de la peticion:

```
{"operation":"upload","transfers":["basic","multipart","xet"],"objects":[{"oid":"ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5","size":27},{"oid":"a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f","size":300000}],"hash_algo":"sha256","ref":{"name":"main"}}
```

Respuesta:

```
content-type: application/json
content-length: 802

{"objects": [{"oid": "ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5", "size": 27, "actions": {"upload": {"href": "http://127.0.0.1:40097/hf/hf-hosted/lfs/put/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5", "header": {}}, "verify": {"href": "http://127.0.0.1:40097/hf/hf-hosted/lfs/verify/ab292800e2a00081a9ccdcf5f75158bc1bc854f3fc5069e59d7cddf73150ffa5"}}}, {"oid": "a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f", "size": 300000, "actions": {"upload": {"href": "http://127.0.0.1:40097/hf/hf-hosted/lfs/put/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f", "header": {}}, "verify": {"href": "http://127.0.0.1:40097/hf/hf-hosted/lfs/verify/a88fa538cd8bf45609cfe4eb4b41325c42754d8571a449a0dda79ef8e653a90f"}}}], "transfer": "xet"}
```

#### #5 `GET /hf/hf-hosted/api/models/hodei/echo-model/xet-write-token/main` -> 404

Peticion:

```
authorization: Bearer echo-token-not-a-real-credential
accept: */*
accept-encoding: gzip, deflate
user-agent: huggingface-cli/1.2.3; hf_hub/1.2.3; python/3.14.7
```

Respuesta:

```
content-type: application/json
content-length: 45

{"error":"echo hub does not know this route"}
```

</details>

