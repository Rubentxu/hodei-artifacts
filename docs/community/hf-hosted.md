# Hugging Face hosted de modelos: publicar y resolver con el cliente real

Este documento describe la **modalidad hosted** de la superficie de modelos
de Hugging Face: un modelo **se publica contra la API de Hodei** con el
cliente real (`hf upload`) y **se resuelve** con el cliente real
(`hf download`), y lo que se descarga son **los mismos bytes** que se
publicaron.

No es una imitación del hub: es el dialecto que habla el cliente
`huggingface_hub` 1.2.3, medido contra un servidor de eco y verificado con
el binario del cliente. El **contrato medido** —cada ruta, cada cabecera,
cada cuerpo— está en
[`hf-hosted-contract.md`](hf-hosted-contract.md), con la transcripción
completa de la transacción.

> **Qué no es.** No se proxyan *datasets*, *spaces* ni inferencia; no se
> habla el protocolo Git/LFS/Xet completo; no hay modalidad `group`. El
> proxy de modelos es otra modalidad y tiene su propio documento
> ([`hf-proxy.md`](hf-proxy.md)).

---

## 1. Lo que hace

1. **La creación del repositorio.** El cliente llama a
   `POST /api/repos/create` y recibe la `url` del modelo. La respuesta lleva
   una URL **absoluta** que empieza por el endpoint del cliente: es como el
   cliente aprende el `namespace/name` que va a publicar.
2. **El preupload.** El cliente declara, **por fichero**, el path y el
   tamaño. La respuesta dice en qué modo se sube cada uno: `lfs` para el
   que tiene contenido, `regular` para el vacío. **El umbral lo decide el
   servidor**, no el cliente.
3. **El batch de LFS.** El cliente pregunta, **por objeto**, dónde subir y
   dónde verificar. La respuesta es una **URL firmada** por objeto, y la
   transferencia elegida es `basic` (un `PUT` por fichero).
4. **La subida.** El `PUT` de los bytes **no lleva credencial**: la URL **es**
   la credencial, y está atada a la cuenta, al repositorio, al modelo, al
   digest y al tamaño. El digest se comprueba **mientras** los bytes entran
   en el almacén, así que un `PUT` con otros bytes se rechaza.
5. **El commit.** El cliente manda las operaciones en **ndjson** y recibe el
   `commitOid`: **40 hexadecimales**. Es un nombre que **no se mueve**.
6. **La resolución.** `hf download --revision <commit>` pide el documento de
   esa revisión, resuelve cada fichero y baja **los bytes**.

---

## 2. Requisitos

### 2.1 Una clave de firma en `[signing]`

**La ingesta necesita una clave de firma**, y el motivo está medido: el
cliente sube los bytes con una petición que **no lleva `Authorization`**
(`http_backoff("PUT", upload_url, data=fileobj)` no pasa las cabeceras del
hub). En el hub real la URL de subida es una URL prefirmada de S3; en Hodei
**la URL es la credencial**, así que tiene que estar firmada.

Sin clave, el despliegue **falla cerrado**: la modalidad `hf`/`hosted` no se
anuncia como servida, la creación del repositorio se rechaza con el motivo
explícito y la superficie responde `501` cuando se le pide una URL de
subida. Ver [`configuration.md`](configuration.md) §5.9.

```toml
[signing]
keys = [{ id = "2026-11", secret_file = "/run/secrets/hodei-signing-key" }]
ttl_secs = 300
```

La matriz de capacidades lo dice sin ambigüedad: la celda `hf`/`hosted`
declara `requires: ["signed_urls"]`.

### 2.2 Un repositorio `hf` en modalidad `hosted`

```bash
curl -sS -X POST "http://127.0.0.1:${PORT}/api/v1/catalog/repositories" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{"name":"modelos","format":"hf","mode":"hosted"}'
```

El nombre del repositorio es el prefijo de la superficie: las rutas del
cliente cuelgan de `/hf/{repositorio}/...`.

### 2.3 Autorización

La publicación la autoriza Cedar con la acción `upload_asset` y la lectura
con `download_asset`. Una política que solo conceda la lectura **deniega** la
publicación con un `403`.

---

## 3. Uso con el cliente real

```bash
export HF_ENDPOINT="http://127.0.0.1:${PORT}/hf/modelos"
export HF_TOKEN="${HODEI_TOKEN}"

# Publicar: la creación, el preupload, el batch, los bytes y el commit.
hf upload hodei/demo-model ./demo-model --commit-message "primera version"

# Resolver por commit: lo mismo que se publicó, byte a byte.
hf download hodei/demo-model --revision <commitOid>
```

`HF_TOKEN` es la credencial del principal (un `Bearer` del catálogo). El
cliente la lleva en `Authorization: Bearer <token>` en **todas** las
peticiones **menos** en el `PUT` de los bytes, que no lleva ninguna.

La caché del cliente es lo que hace creíble la evidencia: una descarga con
la caché **vacía** y otro `HF_HOME` prueba que los bytes salen de Hodei y no
de la caché de una corrida anterior.

---

## 4. La superficie HTTP

### 4.1 Publicación

| Ruta | Método | Qué hace |
| --- | --- | --- |
| `/hf/{repo}/api/repos/create` | `POST` | Crea (o confirma) el repositorio del modelo. Devuelve `{"url": "<endpoint>/<owner>/<name>"}`. |
| `/hf/{repo}/api/models/{owner}/{name}/preupload/{rev}` | `POST` | Declara el modo de cada fichero (`lfs` o `regular`). |
| `/hf/{repo}/{owner}/{name}.git/info/lfs/objects/batch` | `POST` | Pregunta por cada objeto: dónde subir y dónde verificar. El `batch` va dirigido al nombre **`.git`** del modelo: es lo que hace el cliente. |
| `/hf/{repo}/lfs/put/{owner}/{name}/{oid}/{size}` | `PUT` | Los bytes de un objeto. **Sin credencial**: la URL firmada es la credencial. |
| `/hf/{repo}/lfs/verify/{owner}/{name}/{oid}` | `POST` | Verifica que el objeto está y tiene la longitud declarada. |
| `/hf/{repo}/api/models/{owner}/{name}/commit/{rev}` | `POST` | El commit, en ndjson. Responde `{"commitUrl": ..., "commitOid": "<40 hex>"}`. |
| `/hf/{repo}/api/models/{owner}/{name}/branch/{branch}` | `POST` | Crea una rama: su cabeza es el commit de un árbol vacío. |

### 4.2 Resolución

| Ruta | Método | Qué hace |
| --- | --- | --- |
| `/hf/{repo}/api/models/{owner}/{name}/revision/{rev}` | `GET` | Documento de la revisión. `sha` es el commit. |
| `/hf/{repo}/api/models/{owner}/{name}` | `GET` | El modelo en la cabeza de su rama. |
| `/hf/{repo}/api/models/{owner}/{name}/tree/{rev}` | `GET` | El árbol de una revisión. El cliente lo pide cuando los `siblings` del documento no son de fiar (más de 1000 ficheros, o vacíos). |
| `/hf/{repo}/{owner}/{name}/resolve/{rev}/{fichero}` | `HEAD`/`GET` | El `302` con la `Location` del blob, o los bytes directamente. |
| `/hf/{repo}/cdn-lfs/{owner}/{name}/{commit}/{sha256}/{fichero}` | `HEAD`/`GET` | Los bytes del blob de una revisión fijada. El commit y el digest juntos son los que desambiguan el fichero: un mismo nombre en dos revisiones son dos contenidos. |

El `resolve` responde con un `302` cuya `Location` es **una ruta de esta
misma superficie**: el cliente nunca ve la dirección de un CDN, porque la
redirección se sigue aquí, bajo la política de egreso del servicio.

---

## 5. El commit: un nombre que no se mueve

El commit de una revisión publicada es un **sha1 de 40 hexadecimales**, y no
un sha256. La razón está en el cliente: `REGEX_COMMIT_HASH` es
`^[0-9a-f]{40}$`, así que **una revisión solo se trata como commit si son 40
hexadecimales en minúsculas**, y `--parent-commit` se valida con
`REGEX_COMMIT_OID = [A-Fa-f0-9]{5,40}`.

El commit se calcula sobre el **árbol** de la revisión (la lista ordenada de
`digest filename`), el padre, el resumen y el **momento** de la publicación.
Por eso **dos publicaciones del mismo contenido en instantes distintos
producen commits distintos**: el commit nombra la publicación, no solo el
contenido. Lo que nombra el contenido, y solo el contenido, es el **sha256**
de cada fichero.

Las **dos** cosas que nombran son distintas y cada una queda atada a lo que

- el **commit** (40 hex) nombra la **revisión**;
- el **sha256** nombra el **contenido** de cada fichero.

---

## 6. Cuándo es visible una revisión

Una revisión **solo** es visible cuando sus objetos están completos. El
orden de la publicación es deliberado:

1. los **bytes** de cada fichero, al almacén de contenido (direccionados por
   su sha256);
2. el **documento** del commit, que nombra los ficheros y sus digests;
3. la **cabeza** de la rama, que se mueve al commit con la precondición
   optimista del seam de publicación.

Un commit que nombra un objeto que **no** se subió se rechaza con un `409`
y **no deja revisión visible**: la cabeza de la rama no se movió. Un commit
que nombra un objeto de **longitud distinta** de la declarada se rechaza con
un `400`.

El contenido ya publicado **no se modifica**: el commit se publica como un
activo **inmutable**, y publicar dos veces el mismo commit con contenido
distinto es un conflicto que **falla el commit** en vez de cambiar lo que un
commit dice.

---

## 7. Los límites que se declaran

### 7.1 Xet no se sirve

El cliente **ofrece** `xet` en el batch de LFS, pero el **servidor elige** la
transferencia. Hodei elige siempre `basic` y **no** implementa
`xet-write-token`. Un modelo con un fichero de más de 50 GB **no se puede
descargar** por la vía clásica, porque el cliente rechaza por HTTP lo que
pasa de `MAX_HTTP_DOWNLOAD_SIZE` y pide Xet. El límite se declara; **no se
simula Xet**.

### 7.2 `multipart` no se sirve

El batch no lleva `chunk_size`: cada fichero se sube entero en un `PUT`. La
variante por partes del protocolo LFS no la habla esta superficie.

### 7.3 El sembrado y lo publicado son espacios separados

El contenido que el operador **sembró** se sigue leyendo por el mismo
dialecto (HSP-218), y lo que el cliente **publica** se lee por el mismo
dialecto (este incremento). Pero **no se mezclan**: lo publicado vive en
sus propios assets, con su commit, y la cabeza de la rama `main` es la del
contenido publicado cuando lo hay. Un modelo sembrado que nadie publica
sigue sirviendo el sembrado.

### 7.4 Los assets huérfanos de una publicación fallida

Si una publicación se queda a medias (un objeto que no se subió, la cuota
excedida, una negativa de Cedar), los **bytes ya subidos** quedan en el
almacén de contenido: no hay reversión destructiva sobre los blobs. Lo que
**no** queda es la revisión: sin commit no hay revisión visible. El
almacén de contenido es un CAS, y un CAS no borra por caducar una entrada.

### 7.5 Lo que la publicación **no** decide

La publicación no crea el repositorio del catálogo: eso lo hace
`POST /api/v1/catalog/repositories`. `POST /api/repos/create` es la ruta del
dialecto que el cliente recorre, y su respuesta le dice **dónde** va a
publicar. Un `409` con el repositorio ya existente se tolera, porque el
cliente llama a la creación con `exist_ok=True` siempre.

---

## 8. Los errores que el cliente ve

| Situación | Respuesta |
| --- | --- |
| Publicación sin credencial, o con una que el catálogo no verifica | `401` |
| Cedar deniega `upload_asset` | `403` |
| La URL de subida no es de este despliegue, o ha caducado | `403` |
| El commit nombra un objeto que no se subió | `409` |
| El commit no se apoya en la cabeza de la rama | `409` |
| La rama ya existe | `409` |
| La cuota de la cuenta se excede | `413` |
| El objeto no tiene la longitud que declara | `400` |
| El despliegue no tiene clave de firma | `501` |
| Un `PUT` de bytes sobre un repositorio que no es `hosted` | `405` |
| Una escritura sobre una ruta que solo se lee (el `resolve` de un fichero) | `405` |

Una respuesta de error **no** nombra la credencial del cliente, ni la
dirección de ningún upstream.

---

## 9. La evidencia

La evidencia de una publicación **no** es un `exit 0` del cliente: es el
**sha256 de lo instalado** igual al **sha256 de lo publicado**, y el `GET`
de los bytes **en la transcripción**.

Un `exit 0` con ficheros de **0 bytes** y sin un solo `GET` es posible: si la
superficie declara un tamaño que no es el del contenido, el cliente da la
descarga por buena **sin pedir los bytes**. Por eso la superficie nunca
declara un tamaño que no sea el del contenido que sirve.

La suite que lo verifica es
[`tests/hsp369_hf_hosted_client.rs`](../../tests/hsp369_hf_hosted_client.rs):

```bash
export HODEI_GRAPH_IT_ENDPOINT=127.0.0.1:<grpc>
export HODEI_GRAPH_IT_ADMIN=127.0.0.1:<http>
export HODEI_GRAPH_IT_USER=groot
export HODEI_GRAPH_IT_PASSWORD=password
export HODEI_REQUIRE_IT=1

export HF_BIN=/var/mnt/DiscoAgentic/tools/hf-toolchain/bin/hf

cargo test --test hsp369_hf_hosted_client -- --test-threads=1
```

La suite **falla si el cliente no está**: un cliente ausente no es un verde.
