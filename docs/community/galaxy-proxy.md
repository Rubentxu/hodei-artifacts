# Proxy de Ansible Galaxy (collections)

Un repositorio de formato `galaxy` en modo **proxy** resuelve contra un
servidor Ansible Galaxy declarado en su configuración: el cliente
(`ansible-galaxy` 2.19.x) pregunta a Hodei y Hodei pregunta al upstream,
**sin saltarse la salida a red** y **sin enseñar al cliente ninguna URL
temporal** del upstream.

La superficie habla la **API v3 de collections**. La API legacy de **roles**
no se sirve: `ansible-galaxy role` no la habla y el proxy no la anuncia.

Esta página es la referencia de uso de ese modo. La gramática del dialecto
vive en [`crates/hodei-catalog/src/galaxy.rs`](../../crates/hodei-catalog/src/galaxy.rs)
y sus efectos en [`src/handlers/galaxy.rs`](../../src/handlers/galaxy.rs).

## 1. Qué resuelve el proxy

El cliente resuelve una collection en cuatro pasos, y el proxy sirve los
cuatro:

| Paso | Ruta del dialecto | Qué es |
| --- | --- | --- |
| El descubrimiento | `GET /galaxy/{repo}/api/` | El documento `available_versions`: el proxy anuncia `v3` y solo `v3`. |
| La colección | `GET /galaxy/{repo}/api/v3/collections/{ns}/{name}/` | La identidad de la collection y su `updated_at`, que el cliente usa para invalidar su caché. |
| Las versiones | `GET /galaxy/{repo}/api/v3/collections/{ns}/{name}/versions/` | La página paginada (`meta`, `links.next`, `data`). |
| La versión | `GET /galaxy/{repo}/api/v3/collections/{ns}/{name}/versions/{version}/` | El `download_url`, el `artifact.sha256`, las dependencias y las firmas (de la representación, no del documento del upstream: ver §2). |
| El artefacto | `GET /galaxy/{repo}/artifact/{sha256}/{file}` | Los bytes de la collection, con el digest que el documento de versión declara. |

El upstream se pregunta en la **misma** tabla de rutas: el proxy pide al
upstream `api/v3/collections/{ns}/{name}/...` y lo que el upstream
responde es lo que el cliente lee.

## 2. Lo que el proxy reescribe y lo que conserva

Son tres cosas, y las tres importan:

- **Los enlaces son del proxy.** El `href` de la colección y de cada
  versión, y el `links.next` de la página, son rutas de Hodei. El cliente
  sigue el `links.next` y no puede salirse del proxy hacia el upstream.
- **El `download_url` es del proxy.** El URL que declara el upstream puede
  ser una **URL firmada y temporal** (la forma habitual de servir un
  artefacto). El cliente no la ve nunca: la pide el proxy, dentro de su
  propia política de salida, y sirve los bytes que encuentra.
- **El `sha256`, las dependencias y las firmas son del upstream.** El
  cliente verifica el artefacto descargado contra el mismo digest que
  declaró el upstream, y el proxy **comprueba esos bytes contra ese digest
  antes de servirlos**. Un artefacto cuyos bytes no son los declarados no
  se publica ni se sirve: queda en *quarentena*, con su recibo.

Lo que el cliente lee de los **documentos** (la colección, la página de
versiones y una versión) es la **representación** que el proxy guarda, no
el documento que envió el upstream. La diferencia se ve en las **firmas**:
de cada firma la representación conserva **solo sus hojas de texto** —la
firma y la clave con la que se firma—, y lo que no es texto no pasa. Es
decir, lo que se **sirve** es la representación, y el proxy **no certifica
el contenido** de lo que el upstream escribió dentro de ella (ver el límite
de §3).

Las versiones que el upstream declara se sirven **en el orden del upstream**
y con sus propios `created_at`: el proxy no ordena lo que no ha leído.

## 3. La redirección firmada

El upstream real entrega el artefacto con una cadena de redirecciones, y
la última suele apuntar a un almacenamiento con **firma y caducidad**. El
proxy las sigue **una a una y por su cuenta**:

- cada salto se juzga con la **política de salida** del servicio (los hosts
  permitidos, `HODEI_PROXY__ALLOWED_HOSTS`): un host que no está permitido
  no se visita y la descarga falla con un `502`;
- una redirección **a otro origen** solo se sigue si el repositorio lo
  permite (`proxy.upstream.redirects.cross_origin`), y una redirección que
  baja de `https` a `http` no se sigue nunca;
- la **credencial del upstream** viaja solo al origen del upstream: el host
  al que lleva la redirección no recibe ninguna credencial;
- la **credencial de la URL temporal** —la del `download_url`, que es
  donde viaja la firma— **no se escribe en lo que el proxy guarda**: de los
  documentos del upstream el proxy guarda una **representación** —los
  campos de los que está hecho el dialecto, y nada más— sin el
  `download_url`; y el recibo anota el origen y el camino del origen
  final, nunca su query, que es donde viaja la firma.

### Qué es exactamente lo que no se persiste

La promesa de esta versión es **una y comprobable**: *la credencial de la
URL temporal* (`download_url`) *no se persiste*, ni en el CAS, ni en los
recibos, ni en el log, ni en las cabeceras, ni en los errores.

La representación se construye por **allowlist de campos**, no de valores:
se conservan los campos que el dialecto necesita y **el texto que el
upstream escribió dentro de ellos se conserva tal cual, sin verificarlo**.
Eso incluye los **subárboles opacos** del documento de versión —las
dependencias, las tags y las firmas—, de los que se guarda su texto (y solo
su texto: una hoja que no es texto no se guarda). Si el upstream escribiera
un secreto en una tag, **quedaría guardado**, porque el proxy no puede
saber que lo es. El proxy **no certifica** el contenido de esos textos: lo
que certifica es el digest de los bytes que él guarda.

Por eso lo que se **sirve** al cliente es la representación —con las
firmas filtradas a sus hojas de texto—, y no el documento del upstream.

### El límite: los blobs heredados no se purgan

Lo que una **versión anterior** del proxy dejó en el store —el documento
crudo del upstream, con su `download_url` dentro— **sigue en reposo**: esta
versión **no borra blobs ni recibos**, porque el borrado es decisión del
operador y no suya. Ese residuo:

- **no se sirve**: una entrada de caché solo se sirve si **es una
  representación**, y la condición real de eso es un **punto fijo**: al
  aplicar la sanitización al documento guardado tiene que devolver el
  mismo documento. El documento crudo del upstream no es un punto fijo
  (tiene el `download_url` de más), así que no se sirve. Una entrada que
  no lo es se vuelve a pedir al upstream de forma **incondicional** y se
  reemplaza en su sitio en la siguiente petición;
- **no se regenera solo**: la entrada heredada solo desaparece cuando el
  documento se vuelve a pedir y la representación lo reemplaza en el mismo
  sitio;
- **no se purga de forma automática**: quitarla del store es una operación
  manual del operador, y hasta entonces el residuo **sigue en reposo**.

La condición que resuelve el límite es **la purga manual de esos blobs**,
decidida por el operador. Hasta que se decida, el residuo permanece en
reposo y el proxy se comporta como se ha descrito: no lo sirve y lo
reemplaza cuando vuelve a preguntar el documento.

## 4. Cómo se declara el repositorio

El repositorio se declara con el formato `galaxy` y el modo `proxy`, con la
configuración del upstream en `config_settings.proxy`:

```json
{
  "key": "galaxy-proxy",
  "format": "galaxy",
  "proxy": {
    "upstream": {
      "id": "galaxy",
      "url": "https://galaxy.ansible.com/",
      "scopes": ["/"],
      "redirects": { "max": 3, "cross_origin": true },
      "credential_ref": "env:GALAXY_TOKEN"
    },
    "cache": {
      "ttl": { "metadata_secs": 300 }
    }
  }
}
```

- `url` es la raíz del servidor Galaxy. Hodei le añade las rutas de la
  API v3 (`api/v3/collections/...`).
- `scopes` son **prefijos de los assets** que el proxy puede pedir. Con
  `["/"]` se permite todo.
- `redirects.cross_origin` es lo que permite seguir la redirección firmada
  hacia el almacenamiento que no es el upstream. Sin ella, una redirección
  a otro origen se rechaza.
- `credential_ref` nombra una variable de entorno (nunca el secreto). El
  operador tiene que autorizar el nombre con `HODEI_PROXY__ALLOWED_CREDENTIALS`;
  sin esa lista, la variable no se lee.
- `cache.ttl.metadata_secs` es el tiempo de vida de los **documentos** (la
  colección, sus versiones, una versión): el upstream los republica cuando
  publica una versión nueva, así que un TTL de unos minutos es lo
  habitual. Los **bytes** del artefacto no tienen TTL por defecto: una
  versión no cambia.

### Topes de bytes

Los topes no son los mismos en todas partes, y conviene saber cuál es cuál:

| Qué | Tope |
| --- | --- |
| Los **documentos** del upstream (la colección, sus versiones, una versión) | **1 MiB**, tope fijo del proxy, y el `proxy.upstream.max_bytes` del operador cuando este sea menor |
| Los **bytes** del artefacto | El `proxy.upstream.max_bytes` del operador (y el techo del servicio, 1 GiB) |
| La **publicación** hosted (`ansible-galaxy collection publish`) | El `server.max_body_size` del operador (10 MiB por defecto) y 256 MiB de expansión descomprimida de la collection |

El tope de **1 MiB de los documentos** es del proxy y no se configura: los
documentos del dialecto son metadatos y son pequeños. Uno mayor se rechaza
con un `502` en vez de degradarse. Ese tope **no aplica al artefacto**
(que sigue con el `max_bytes` del operador) **ni a la publicación hosted**
(que sigue con los topes del operador).

### El canal `trusted` y las concesiones por digest

Un repositorio proxy puede declarar el canal `trusted`, y entonces cada
digest que se sirve necesita una **concesión activa** por digest. Con esta
versión hay que distinguir dos digests:

- El **artefacto** es el del upstream, byte a byte: su concesión —la del
  `sha256` que el documento de versión declara— **no cambia** y sigue
  valiendo.
- Los **documentos** que el proxy sirve son una representación propia, y su
  digest **no** es el digest del documento que envió el upstream. Una
  concesión que nombraba el documento del upstream **deja de casar** y hay
  que **re-emitirla** contra el digest de la representación.

El digest de la representación es el de los bytes que el proxy guarda, y se
lee en el registro del catálogo de la ruta del documento
(`documents/galaxy/...`) y en el recibo de provenance que la respalda. Un
despliegue que ya servía con el canal `trusted` tiene que **re-emitir sus
concesiones de documentos** antes de esperar que el proxy los sirva; las
del artefacto se dejan como están.

## 5. Lo que el proxy no hace

- **No publica.** Un `ansible-galaxy collection publish` contra un
  repositorio en modo proxy es un `405`: el proxy no escribe en el
  upstream ni publica contenido propio.
- **No sirve la API de roles.** La superficie es de collections v3; la API
  legacy de roles no se anuncia ni se responde.
- **No compone grupos.** El modo `group` de Galaxy sigue sin declararse:
  componer una resolución entre varios miembros no está probado con el
  cliente real.
- **No entrega la URL del upstream.** Ni en el documento de versión ni en
  la respuesta del artefacto: el cliente no ve el upstream.
- **No certifica el contenido de los textos opacos.** Lo que el upstream
  escribió en las dependencias, las tags y las firmas se guarda y se sirve
  **tal cual**: el proxy comprueba el digest de los bytes que él guarda, no
  lo que esos bytes dicen. La excepción es que solo sobrevive el **texto**:
  una hoja que no es texto no se guarda.
- **No agrupa las descargas de los documentos.** El artefacto sí pasa por
  el coalescedor del proxy (dos peticiones simultáneas del mismo artefacto
  comparten una descarga), pero los **documentos** no: dos peticiones
  simultáneas del mismo documento pueden preguntar al upstream las dos.
- **No recuerda los errores de los documentos.** Un `404` del upstream por
  un documento no se memoriza y la siguiente petición lo vuelve a
  preguntar. Los errores del artefacto sí pasan por la caché negativa del
  proxy, cuando el repositorio declara `cache.negative_secs`.

## 6. Uso con el cliente

```bash
# La credencial del hub, que el cliente manda como `Authorization: Token`.
ansible-galaxy collection install hodei.demo:1.0.0 \
  --server https://hodei.example/galaxy/galaxy-proxy \
  --api-key "$HODEI_TOKEN"
```

El cliente pide el descubrimiento, la colección, sus versiones y la
versión, y baja el artefacto de la URL que **Hodei** declara. La verificación
del `sha256` la hace el cliente contra el digest que Hodei declara, que es
el del upstream.

## 7. Sin red

Un proxy puede trabajar sin red: con `proxy.cache.offline = true` (o con el
servicio en `HODEI_PROXY__OFFLINE=true`) el proxy sirve **solo** lo que ya
verificó, con la procedencia de su recibo, y lo que no tiene responde con
un error en vez de degradarse a otra cosa. Una instalación con la caché del
cliente vacía se resuelve entonces desde la caché del proxy, con los mismos
bytes y el mismo digest.

## 8. Cómo se verificó

La suite [`tests/hsp217_galaxy_client.rs`](../../tests/hsp217_galaxy_client.rs)
usa el **cliente real** (`ansible-galaxy` 2.19.x, en `GALAXY_BIN` o en el
`PATH`):

1. el cliente construye la collection con `collection build` y la instala
   con `collection install` a través del proxy, contra un upstream de
   laboratorio que entrega el artefacto por una **redirección firmada**;
2. `collection verify` compara lo instalado con lo que la superficie
   sirve y sale con «Successfully verified»;
3. con el upstream apagado, una instalación con la caché del cliente fría
   se resuelve **desde la caché del proxy**;
4. un `collection publish` contra el proxy es rechazado: el proxy no
   publica.

La suite [`tests/hsp367_galaxy_proxy.rs`](../../tests/hsp367_galaxy_proxy.rs)
contrasta lo mismo al nivel de protocolo, con los casos negativos:

- el documento que el cliente lee no contiene ni la URL firmada ni el host
  al que la redirección lleva;
- una redirección a un host que la política de salida no permite no se
  sigue y el artefacto no se sirve;
- una redirección a otro origen se rechaza cuando el repositorio no la
  permite;
- la credencial del upstream llega al upstream y **no** al host de la
  redirección;
- unos bytes que no son los que el upstream declaró no se sirven;
- el proxy no publica: un `POST` contra la ruta de publish es un `405` y el
  upstream solo recibe lecturas.

La suite del cliente exige el cliente: sin `ansible-galaxy` 2.19.x
**falla** diciendo que falta, no se salta en verde.
