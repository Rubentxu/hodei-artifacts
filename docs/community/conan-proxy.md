# Proxy de Conan 2

Un repositorio de formato `conan` en modo **proxy** resuelve contra un
remote de Conan 2 declarado en su configuración: el cliente (`conan` 2.x)
pregunta a Hodei y Hodei pregunta al upstream, **sin ejecutar ninguna
receta** y **sin reescribir nada** de lo que el upstream declara.

Esta página es la referencia de uso de ese modo. La gramática del dialecto
vive en [`crates/hodei-catalog/src/conan.rs`](../../crates/hodei-catalog/src/conan.rs)
y sus efectos en [`src/handlers/conan.rs`](../../src/handlers/conan.rs).

## 1. Qué resuelve el proxy

El cliente de Conan 2 resuelve una dependencia en dos pasos, y el proxy
sirve los dos tal como el upstream los declara:

| Paso | Ruta del dialecto | Qué es |
| --- | --- | --- |
| La revisión de la receta | `GET /v2/conans/{n}/{v}/{u}/{c}/latest` | El **RREV** que el upstream declara. |
| El fichero de la receta | `GET /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/files/{file}` | Los bytes del fichero, con su manifiesto. |
| La revisión del paquete | `GET /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/packages/{pid}/latest` | El **PREV** que el upstream declara para ese `package_id`. |
| El fichero del paquete | `GET /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/packages/{pid}/revisions/{prev}/files/{file}` | El `conan_package.tgz` y su manifiesto. |

Las rutas de listado (`/revisions`, `/packages`, `/packages/{pid}/revisions`),
la de búsqueda (`/v2/conans/search`) y las instantáneas de ficheros
(`/files` sin fichero detrás) también se sirven: son los **documentos** del
dialecto y llegan del upstream tal cual.

La identidad se conserva entera:

- el **RREV** es el que el upstream declara para la receta;
- el **package_id** es el que el cliente calculó (evaluando la receta en su
  propia máquina, no en el servidor);
- el **PREV** es el que el upstream declara para ese `package_id`;
- los **manifiestos** (`conanmanifest.txt`, `conanamanifest.txt`) son los del
  upstream, byte a byte.

Dos revisiones nunca comparten un byte: los bytes de un fichero viven bajo
la ruta que nombra su revisión (`recipes/{n}/{v}/{u}/{c}/{rrev}/{file}` y
`packages/{n}/{v}/{u}/{c}/{rrev}/{pid}/{prev}/{file}`), que es la misma
disposición que usa el modo *hosted*. Un upstream que entrega **otros**
bytes para una revisión ya publicada está en quaiumbra: el contenido se
retiene y no se sirve.

## 2. Cómo se declara el repositorio

El repositorio se declara con el formato `conan` y el modo `proxy`, con la
configuración del upstream en `config_settings.proxy`:

```json
{
  "key": "conan-proxy",
  "format": "conan",
  "proxy": {
    "upstream": {
      "id": "conancenter",
      "url": "https://center2.conan.io/",
      "scopes": ["recipes/", "packages/", "documents/conan/"],
      "max_bytes": 104857600
    },
    "cache": {
      "ttl": { "metadata_secs": 300 }
    }
  }
}
```

- `url` es la raíz del remote de Conan 2. Hodei le añade las rutas del
  dialecto (`v2/conans/...`): el upstream es un remote de Conan 2, no un
  mirror de ficheros.
- `scopes` son **prefijos de los assets** que el proxy puede pedir. Un asset
  fuera de them scope no se pide siquiera. Con `["/"]` se permite todo.
  Los tres prefijos del ejemplo son las tres ramas que el proxy usa: los
  bytes de las recetas (`recipes/`), los bytes de los paquetes
  (`packages/`) y los documentos del dialecto (`documents/conan/`).
- `cache.ttl.metadata_secs` es el tiempo de vida de los **documentos**: el
  `latest` de una receta cambia cuando el upstream publica una revisión
  nueva, así que un TTL de 0 (revalidar en cada lectura) o de unos minutos
  es lo habitual. Los **bytes** no tienen TTL por defecto: una revisión no
  cambia.

## 3. Lo que el proxy no hace

- **No publica.** Un `conan upload` contra un repositorio en modo proxy
  es un `405`: el proxy no escribe en el upstream ni en el catálogo como
  contenido publicado.
- **No ejecuta recetas.** La evaluación de la receta la hace el cliente,
  en su máquina. El servidor solo mueve bytes y documentos.
- **No compone grupos.** El modo `group` de Conan sigue sin declararse:
  componer una resolución entre varios miembros no está probado con el
  cliente real.
- **No reescribe manifiestos.** Un manifiesto que no corresponde a los
  bytes que lo acompañan es un problema del upstream, no algo que el proxy
  pueda corregir.

## 4. Uso con el cliente

```bash
# El remote de Hodei, con su credencial.
conan remote add hodei https://hodei.example/conan/conan-proxy
conan remote login hodei alice -p "$HODEI_TOKEN"

# La instalación de un paquete precompilado, con el perfil que decide
# el package_id.
conan install --requires=hello/1.0.0@hodei/stable -pr:a default -r hodei
```

El `conan remote login` usa el dialecto de autenticación de Conan
(`GET /v2/users/authenticate` con Basic): el servicio verifica la
contraseña como credencial *bearer* del principal y la devuelve como token.

## 5. Sin red

Un proxy puede trabajar sin red: con `proxy.cache.offline = true` (o con el
servicio en `HODEI_PROXY__OFFLINE=true`) el proxy sirve **solo** lo que ya
verificó, con la procedencia de su recibo, y lo que no tiene responde con
un `503` en vez de degradarse a otra cosa. Una instalación con la caché del
cliente vacía se resuelve entonces desde la caché del proxy, con los mismos
bytes y las mismas revisiones.

## 6. Alcance con ConanCenter

El upstream de referencia es [ConanCenter](https://center2.conan.io/), un
remote de Conan 2 con revisiones. El proxy sirve de él las rutas del
dialecto que el cliente usa para resolver:

- `GET /v1/ping` (respondido por Hodei, no por el upstream);
- `GET /v2/users/authenticate` y `GET /v2/users/check_credentials`
  (respondidos por Hodei);
- `GET /v2/conans/search`;
- `GET /v2/conans/{n}/{v}/{u}/{c}/latest`;
- `GET /v2/conans/{n}/{v}/{u}/{c}/revisions`;
- `GET /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/files`;
- `GET /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/files/{file}`;
- `GET /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/packages`;
- `GET /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/packages/search`;
- `GET /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/packages/{pid}/latest`;
- `GET /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/packages/{pid}/revisions`;
- `GET /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/packages/{pid}/revisions/{prev}/files`;
- `GET /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/packages/{pid}/revisions/{prev}/files/{file}`.

Lo que **no** se sirve desde el upstream, y por qué:

- `PUT` de ficheros (subida): el proxy no publica.
- `DELETE` de recetas o de paquetes: el proxy no borra en el upstream.
- La ruta `GET /v2/conans/{n}/{v}/{u}/{c}/search` (búsqueda de paquetes sin
  revisión) no es parte de la tabla de rutas del dialecto que sirve esta
  superficie, ni en modo *hosted* ni en modo *proxy*: la búsqueda de
  paquetes con revisión (`.../revisions/{rrev}/packages/search`) sí se
  sirve.

ConanCenter no declara el checksum HTTP de sus respuestas, así que el
upstream se declara con `require_checksum` apagado (el valor por defecto):
la verificación de los bytes es la del propio dialecto, la del manifiesto
que acompaña al fichero.

## 7. Cómo se verificó

La suite [`tests/hsp159_conan_client.rs`](../../tests/hsp159_conan_client.rs)
usa el **cliente real** (`conan` 2.x, en `CONAN_BIN` o en el `PATH`):

1. el cliente crea la receta con dos perfiles y la sube con `conan upload`
   a un remote de Conan 2 de laboratorio que la propia suite sirve;
2. un cliente con la caché vacía instala el paquete precompilado a través
   del proxy, y los bytes que landing en su caché son los del upstream;
3. con el servicio sin red y la caché del cliente vacía, la instalación se
   resuelve desde la caché del proxy;
4. un upstream que cambia los bytes de una revisión no los sirve, una
   revisión que el upstream no tiene responde `404` y un `PUT` contra el
   proxy responde `405`.

La suite exige el cliente: sin `conan` 2.x **falla** diciendo que falta,
no se salta en verde.
