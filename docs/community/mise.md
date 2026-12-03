# Releases binarias internas instalables con `mise`

Esta página es la guía de uso de la distribución de **releases binarias
internas** de un registro Hodei Artifacts: un equipo publica la
distribución de su herramienta (tarball con el ejecutable y su checksum
SHA-256) en un repositorio **Raw hosted**, y quien la consume la instala
con [`mise`](https://mise.jdx.dev) mediante su backend `http`, con el
checksum verificado por el propio cliente y la versión bloqueada en un
`mise.lock` reproducible.

No hay ningún formato nuevo: una release es **contenido en una ruta** de
un repositorio Raw, servido por la superficie Raw que ya existe (misma
autenticación, misma decisión de Cedar, mismo canal de confianza, mismo
CAS). La lista de versiones que `mise` descubre está **derivada del
catálogo**: no hay índice que mantener ni que puedas desincronizar.

> **Cómo se verificó.** El recorrido completo de esta página se ejecuta
> en `tests/raw_conformity_uat.rs` (casos `UNI-B01-*`) contra el binario
> real del servicio y el cliente real `mise 2026.8.6`, sobre Dgraph real
> con ACL.

## 1. La convención de una release

Todo vive en un repositorio Raw hosted, con una convención de rutas
determinista:

```
mise/{tool}/{version}/{tool}-{version}-{os}-{arch}.tar.gz
mise/{tool}/{version}/{tool}-{version}-{os}-{arch}.tar.gz.sha256
mise/{tool}/versions.txt            ← derivada del catálogo (no se publica)
```

- **El tarball** lleva el ejecutable (o los ejecutables) de la release.
  `mise` desempaqueta y deja en el `PATH` lo que encuentre.
- **El sidecar `.sha256`** lleva la línea de `sha256sum`
  (`<digest>  <nombre-del-fichero>`), para que quien escribe el
  `mise.toml` copie el digest del registro y no de memoria.
- **`versions.txt`** la sirve el registro: cada fichero publicado bajo
  `mise/{tool}/{version}/` hace aparecer esa `version` en la lista. No se
  publica, no se edita y no puede preceder a los ficheros que nombra; si
  un publicador publica un asset **en** esa ruta, el suyo gana y el
  registro deja de derivarla.

La versión es la que tú escribes en la ruta. Un cambio de contenido en la
misma ruta es un **409**: la ruta de una release es inmutable, y por eso
un digest fijado en un `mise.lock` sigue siendo verdad.

## 2. Publicar una release

Con una credencial de usuario con permiso `UploadAsset` sobre el
repositorio (o una credencial de publicador de confianza, HSP-152):

```sh
# Construye el tarball con el ejecutable dentro.
tar czf hodei-hello-1.0.0-linux-x64.tar.gz hodei-hello-1.0.0
DIGEST=$(sha256sum hodei-hello-1.0.0-linux-x64.tar.gz | cut -d' ' -f1)
printf '%s  hodei-hello-1.0.0-linux-x64.tar.gz\n' "$DIGEST" \
  > hodei-hello-1.0.0-linux-x64.tar.gz.sha256

BASE="http://127.0.0.1:8181/repository/tools"

# El tarball, con su digest declarado: si lo que llega no coincide, el
# registro lo rechaza.
curl -sf -X PUT "$BASE/mise/hodei-hello/1.0.0/hodei-hello-1.0.0-linux-x64.tar.gz" \
  -H "Authorization: Bearer $TOKEN" \
  -H "x-checksum-sha256: $DIGEST" \
  --data-binary @hodei-hello-1.0.0-linux-x64.tar.gz

# El sidecar del checksum.
curl -sf -X PUT "$BASE/mise/hodei-hello/1.0.0/hodei-hello-1.0.0-linux-x64.tar.gz.sha256" \
  -H "Authorization: Bearer $TOKEN" \
  -H "x-checksum-sha256: $(sha256sum hodei-hello-1.0.0-linux-x64.tar.gz.sha256 | cut -d' ' -f1)" \
  --data-binary @hodei-hello-1.0.0-linux-x64.tar.gz.sha256
```

Ficheros primero; la lista de versiones se deriva sola. Compruébalo:

```sh
curl -sf -H "Authorization: Bearer $TOKEN" \
  "$BASE/mise/hodei-hello/versions.txt"
# 1.0.0
```

## 3. Consumir con `mise`

### 3.1 El `mise.toml` del consumidor

```toml
[tools]
"http:hodei-hello" = { version = "1.0.0", url = "http://127.0.0.1:8181/repository/tools/mise/hodei-hello/{{ version }}/hodei-hello-{{ version }}-{{ os() }}-{{ arch() }}.tar.gz", checksum = "sha256:896df42426e24fc81701c13bc6248d46ef0227be1d27fc8d43925047433161c9", version_list_url = "http://127.0.0.1:8181/repository/tools/mise/hodei-hello/versions.txt" }
```

- `version` fijada: lo que se instala es lo que se escribió, no lo que el
  registro resolviera ese día.
- `checksum`: el digest SHA-256 del tarball, tal y como lo dio el
  sidecar. `mise` lo verifica en cada instalación.
- `url`: la plantilla de la convención de la sección 1. `mise` la
  instancia con la versión, el SO y la arquitectura del consumidor; una
  plataforma para la que no haya release publicada **falla** en vez de
  instalar otra cosa.
- `version_list_url`: la lista derivada del registro. Con ella funcionan
  `mise ls-remote` y `latest`.

### 3.2 La credencial: `.netrc`

La lectura exige autenticación (Cedar decide quién descarga), y la
versión del cliente con la que se verificó esta guía (**mise
2026.8.6**) **no envía cabeceras HTTP propias** en su backend `http`: ni
las que declara la herramienta ni para la lista de versiones. El único
canal de credencial que ese cliente soporta es el clásico `.netrc`, que
envía `Authorization: Basic` con la credencial en el campo *password*.

La superficie Raw de Hodei acepta esa forma: un `Basic` cuyo *password*
es el mismo token Bearer que la API toma siempre. **No es una segunda
credencial ni una verificación más débil**: es el mismo token, el mismo
verificador, la misma decisión de Cedar y el mismo registro de auditoría;
lo único que cambia es el transporte, para clientes que no pueden nombrar
el esquema.

Escribe el `.netrc` de quien consume, fuera del repositorio, con
permisos `0600`:

```
machine 127.0.0.1
login hodei
password eyJhbGciOi...   # el mismo token Bearer de siempre
```

```sh
chmod 600 ~/.netrc
```

Consecuencia deliberada: **el token no aparece en el `mise.toml`, ni en
el `mise.lock`, ni en `argv`, ni en los logs** — y el registro no acepta
credenciales en la URL, así que tampoco ahí.

> **Versiones más nuevas de `mise`.** Si tu cliente ya soporta la opción
> `headers` del backend `http` (introducida después de 2026.8.6),
> `headers = { Authorization = "Bearer {{ env.HODEI_TOKEN }}" }` es la
> forma preferente: el `Basic` de `.netrc` sigue funcionando y no hay
> prisa por cambiar.

### 3.3 Instalar, ejecutar y bloquear

```sh
mise install          # descarga del registro y verifica el checksum
mise exec http:hodei-hello -- hodei-hello --version
# hodei-hello 1.0.0
mise ls-remote http:hodei-hello
# 1.0.0
# 1.1.0
mise lock             # escribe mise.lock con la URL y el checksum
```

El `mise.lock` generado queda junto al `mise.toml` y se **versiona**:

```toml
[[tools."http:hodei-hello"]]
version = "1.0.0"
backend = "http:hodei-hello"

[tools."http:hodei-hello"."platforms.linux-x64"]
checksum = "sha256:896df42426e24fc81701c13bc6248d46ef0227be1d27fc8d43925047433161c9"
url = "http://127.0.0.1:8181/repository/tools/mise/hodei-hello/1.0.0/hodei-hello-1.0.0-linux-x64.tar.gz"
```

### 3.4 Reproducibilidad en una máquina limpia (CI)

Un consumidor nuevo instala **desde el lockfile**, sin resolver nada:

```sh
mise trust .          # primera vez en ese directorio: el config no es de confianza
mise install --locked
mise exec http:hodei-hello -- hodei-hello --version
```

`--locked` exige que cada entrada del lockfile lleve URL y checksum: lo
que se instala es lo que se bloqueó, y el checksum del lockfile se
verifica sobre la descarga. Para fijarlo como comportamiento por defecto,
`locked = true` en la configuración global del consumidor.

### 3.5 Subir de versión

Edita `version` y `checksum` (copia el digest del sidecar nuevo) y
repite `mise lock`. La versión anterior no se toca: sigue publicada,
instalable por quien la tenga bloqueada.

## 4. Lo que se rechaza, cerrado

| Caso | Resultado |
| --- | --- |
| Tarball cuyo contenido no coincide con el digest de `mise.toml` o de `mise.lock` | `mise install` falla con `Checksum mismatch` (Expected/Actual) y **no deja ejecutable instalado**. |
| `mise.lock` con el checksum editado | `mise install --locked` falla comparando el digest esperado con el real; nada se instala. |
| Credencial inválida | El registro responde `401`; `mise` falla sin instalar. |
| Usuario del mismo recurso sin permiso `DownloadAsset` | Cedar responde `403`; `mise` falla sin instalar. |
| Cuenta ajena al repositorio | `404` — la respuesta que no revela si el repositorio existe; `mise` falla sin instalar. |
| Release publicada en un repositorio de canal *trusted* sin promocionar | La versión no aparece en `versions.txt` y la descarga es `404`; tras promocionar (`POST /api/v1/promotions`) se instala. |
| Release con un digest **revocado** | La descarga de ese fichero vuelve a ser `404` y `mise` falla sin instalar. La versión, sin embargo, **sigue listada** en `versions.txt` mientras quede promovido cualquier **otro** digest de la misma release (p. ej. el sidecar `.sha256`): la lista nombra versiones, no digests. Para retirar la versión de `versions.txt`, revoca **todos** los digests de esa release. |
| Reescribir la ruta de una release con otro contenido | `409` del registro: la dirección publica una vez. |
| Publicar un asset en la ruta `versions.txt` | Se sirve **ese** asset y deja de derivarse la lista: el publicador tiene la última palabra. |

## 5. Límites explícitos

- **La lista de versiones es texto plano** (una versión por línea,
  ordenada de menor a mayor). El backend `http` de `mise` la lee tal
  cual; no hay JSON ni semántica de canales (`stable`/`edge`).
- **La inmutabilidad es de la ruta**, no del repositorio: un
  administrador puede configurar `raw.replace = "allow"` en un
  repositorio para permitir reescrituras, y ahí no hay release
  inmutable. Los repositorios de releases no deben declararlo.
- **El checksum lo declara el publicador y lo verifica el cliente**; la
  confianza en *quién* publicó es la del canal: Cedar para el permiso y
  el canal *trusted* para qué software se sirve. La verificación local no
  sustituye a la promoción.
- **`mise` 2026.8.6 verifica lo que descarga, no lo que ya está en
  disco**: si una versión ya está instalada en ese consumidor, editar el
  lockfile no la re-verifica. Instala en máquina limpia (o borra la
  instalación) para forzarla.
- **No hay semántica de paquetes**: la ruta es la convención, y la lista
  de versiones se deriva de los ficheros comprometidos. Un fichero suelto
  bajo `mise/{tool}/` sin directorio de versión no crea versión ninguna.
- Esta guía se verificó con **mise 2026.8.6 linux-x64** sobre un
  despliegue real con Dgraph v25.5.1 y ACL; otras versiones del cliente
  pueden añadir opciones (p. ej. `headers`) que aquí no se asumen.
