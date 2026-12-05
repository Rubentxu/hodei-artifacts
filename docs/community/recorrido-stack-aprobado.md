# El recorrido del stack aprobado: una guía reutilizable

Esta página es la guía de **uso** de un recorrido que ya existe: el
ejemplo `examples/uni-approved-stack` y su recorrido ejecutable
(`tests/hsp381_approved_stack_it.rs`). La gracia del recorrido no es que
sea nuevo, sino que **encadena las superficies que ya hay** — el registro
Raw para releases, el dialecto APM para skills, el subregistro MCP para
descriptores — y deja que **los clientes reales** verifiquen los bytes.

Lo que se obtiene:

- **una herramienta** (release binaria) que instala `mise` y verifica el
  digest de su `mise.lock`;
- **una skill** que instala `apm` y verifica el `resolved_hash` de su
  `apm.lock.yaml`;
- **un descriptor MCP versionado** que un consumidor de tercera parte
  obtiene del subregistro, con el `fileSha256` del artefacto que nombra.

Y, después, lo que el catálogo sabe de lo que se instaló: el digest, el
origen, la aprobación, el perfil de evidencia y las **dependencias
explícitas** que declara el manifiesto.

> **Cómo se verificó.** El recorrido completo de esta página se ejecuta
> en `tests/hsp381_approved_stack_it.rs` contra el binario real del
> servicio y los clientes reales `mise 2026.8.6` y `apm 0.39.2`, sobre
> Dgraph real con ACL. Se camina **dos veces**: la segunda, con la caché
> del cliente vacía y la red externa cerrada.

## 1. Por qué un recorrido y no otro formato nuevo

Un registro de artefactos tiene tres consumidores que ya traen su propio
formato de bloqueo: `mise` con su `mise.lock`, `apm` con su
`apm.lock.yaml` y el contrato MCP con su `fileSha256`. La tentación
natural es inventar un «formato de dependencias» propio, y es
precisamente lo que este recorrido **no** hace.

Lo que hace es **encadenar** lo que hay:

| Pieza | Superficie de Hodei | Cliente que la consume | Pin |
| --- | --- | --- | --- |
| release binaria | Raw hosted | `mise` (backend `http`) | `checksum` del `mise.lock` |
| skill (Agent Skill) | dialecto APM alojado | `apm` | `resolved_hash` del `apm.lock.yaml` |
| descriptor MCP | subregistro MCP v0.1 | cualquier cliente del contrato | `fileSha256` del descriptor |

Cada fila es una superficie que ya se puede usar por separado
(`docs/community/mise.md`, `docs/community/mcp-registry.md`). El recorrido
no añade ninguna: **añade el camino completo**, y con él la parte que
nunca se había medido junta — qué dice el catálogo de lo que se instaló,
y qué cambia cuando se revoca la aprobación.

## 2. El esqueleto del ejemplo

```
examples/uni-approved-stack/
├── mise.toml           # la herramienta y su checksum
├── mise.lock           # el pin que sobrevive al despliegue
├── apm.yml             # el manifiesto de la skill que se consume
├── apm.lock.yaml       # los digests que el cliente resolvió y verificó
├── mcp/
│   └── server.json     # el descriptor versionado, con su fileSha256
└── README.md           # cómo se ejecuta y qué demuestra cada paso
```

Dos reglas gobiernan los tres ficheros:

1. **La dirección del despliegue no está escrita.** Los tres usan
   `{{ env.HODEI_BASE_URL }}`, así que el mismo ejemplo funciona en
   cualquier despliegue y la dirección no es un pin.
2. **La credencial tampoco.** `mise` la toma de un `.netrc` en modo
   `0600`; `apm`, de la configuración del cliente. Ninguno de los dos la
   escribe en el manifiesto, en el lockfile ni en la línea de órdenes.

## 3. Publicar las tres piezas

### 3.1 La release que instala `mise`

La convención de rutas es la de `docs/community/mise.md`: contenido en una
ruta, lista de versiones derivada del catálogo.

```
mise/hodei-hello/1.0.0/hodei-hello-1.0.0-linux-x64.tar.gz
mise/hodei-hello/1.0.0/hodei-hello-1.0.0-linux-x64.tar.gz.sha256
```

El `mise.toml` del consumidor:

```toml
[tools]
"http:hodei-hello" = { version = "1.0.0", url = "{{ env.HODEI_BASE_URL }}/repository/releases/mise/hodei-hello/{{ version }}/hodei-hello-{{ version }}-{{ os() }}-{{ arch() }}.tar.gz", checksum = "sha256:ab76b6...", version_list_url = "{{ env.HODEI_BASE_URL }}/repository/releases/mise/hodei-hello/versions.txt" }
```

### 3.2 La skill que instala `apm`

El paquete es un zip con `apm.yml` en la raíz (que nombra identidad y
versión) y `SKILL.md` bajo `.apm/skills/<nombre>/`. Se publica por el
dialecto APM:

```
PUT /apm/{repositorio}/v1/packages/{propietario}/{paquete}/versions/{versión}
```

El manifiesto del consumidor (`apm.yml`):

```yaml
name: example/approved-stack
version: 0.1.0
dependencies:
  apm:
    - registry: corp-main
      id: acme/web-skills
      version: 1.0.0
```

El `registry: corp-main` es un **alias**: el cliente lo resuelve contra
su configuración (`apm config set registry.corp-main.url`), y el lockfile
es lo que queda commiteado.

### 3.3 El descriptor MCP

El subregistro v0.1 se publica por la superficie administrativa:

```
PUT /api/v1/mcp/servers/acme%2Fweather/versions/1.0.0
```

```json
{
  "name": "acme/weather",
  "version": "1.0.0",
  "packages": [
    {
      "registryType": "npm",
      "registryBaseUrl": "{{ env.HODEI_BASE_URL }}/npm/npm-hosted",
      "identifier": "weather-mcp",
      "version": "1.0.0",
      "fileSha256": "4f32757ac4e7d34334b50598a07e41bb5781bdefa41fcca1762407b3cfb00e1c",
      "transport": { "type": "stdio" }
    }
  ]
}
```

El `fileSha256` es la **dependencia explícita** del descriptor: la relación
entre el servidor y el artefacto es *declarada*, no inferida.

## 4. Consumir el stack: el recorrido de verdad

### 4.1 Con `mise`

```sh
mise trust .            # la primera vez en ese directorio
mise install --locked   # descarga del registro y verifica el checksum
mise exec http:hodei-hello -- hodei-hello --version
```

`--locked` exige URL y checksum en cada entrada: lo que se instala es lo
que se bloqueó.

### 4.2 Con `apm`

```sh
apm -v install --target agent-skills        # resuelve y escribe su lockfile
apm install --target agent-skills --frozen  # verifica contra el lockfile
```

El cliente dice `Deployed files verified against apm.lock.yaml` cuando los
ficheros desplegados son los que el lockfile nombra.

> **Un detalle que sorprende:** el cliente `apm` **no acepta credenciales
> sobre HTTP plano**. Para un registro de desarrollo, la vía es un puente
> TLS delante del servicio (en el recorrido, `socat` con un certificado
> propio y `REQUESTS_CA_BUNDLE` apuntando al bundle). El puente es un
> socket, no otro servicio.

### 4.3 Con el consumidor MCP

El consumidor es un script de Node que habla **el contrato**, no el
producto: pide el subregistro, lee el descriptor, comprueba que el
digest declarado es el de los bytes que descarga e instala esos bytes con
`npm`.

```
GET /v0.1/servers
GET /v0.1/servers/{nombre}/versions/{versión}
```

## 5. Preguntar al catálogo: qué se sabe de lo instalado

Sin inventar ninguna superficie nueva, el catálogo ya responde:

| Pregunta | Superficie | Respuesta |
| --- | --- | --- |
| ¿Qué digest tiene esto? | `GET /api/v1/packages/{repo}/{ruta}` | `digest` |
| ¿De dónde viene? | el mismo | `published` (la publicación, con su momento) |
| ¿Está aprobado? | el mismo | `trust.state` (`trusted` / `quarantined`) y `trust.decision` (quién y cuándo) |
| ¿Qué evidencia hay? | `GET /api/v1/capsules?hrn=...` | el perfil de dimensiones del sujeto |
| ¿Qué depende de qué? | el descriptor | `packages[].fileSha256` |
| ¿Quién lo consume? | `GET /v0.1/servers` | los descriptores que **nombran** ese digest |

Las dos últimas filas son las que conviene no confundir: la **relación es
declarada**, no observada. Que un descriptor nombre un digest dice que
ese servidor declara esa dependencia; **no** dice que nadie lo ejecutó.
El recorrido no inventa un grafo de ejecución, y por eso los «consumidores
conocidos» son exactamente los manifiestos que nombran un digest.

## 6. Revocar: lo que cambia y lo que no

La revocación (`POST /api/v1/promotions/revoke`) retira la **aprobación**,
no los bytes. Lo que cambia depende del canal del repositorio:

| Situación | Resultado |
| --- | --- |
| Release en repositorio de canal **trusted**, revocada | La descarga pasa a `404`; `mise` deja de poder instalarla; la versión desaparece de la lista derivada; la vista de catálogo la esconde igual que la superficie de contenido. |
| Paquete npm en repositorio de canal abierto, con la aprobación revocada | Los bytes **siguen** serviéndose; el catálogo los sigue teniendo y su `trust.state` pasa a `quarantined`; los descriptores que nombran ese digest **siguen siendo consultables**. |

Esa diferencia es el contrato, no un accidente: el canal *trusted* sirve
solo lo que tiene una aprobación viva, así que retirarla retira el
software; el canal abierto sirve lo publicado y lo que la aprobación
añade es la confianza, no el acceso.

## 7. El recorrido en PipelineK local

El recorrido es una suite de integración con Dgraph: necesita un alpha
vivo. En el pipeline vive en la suite `integration (dgraph):formats-a`,
junto al consumidor MCP, y el gate es el mismo de las demás.

```sh
# El alpha y sus credenciales.
export HODEI_GRAPH_IT_ENDPOINT=127.0.0.1:19421
export HODEI_GRAPH_IT_ADMIN=127.0.0.1:19420
export HODEI_GRAPH_IT_USER=groot
export HODEI_GRAPH_IT_PASSWORD=password
export HODEI_REQUIRE_IT=1

cargo test --test hsp381_approved_stack_it -- --test-threads=1
```

Los clientes que hacen falta en la máquina: `mise`, `apm` (vía `mise`),
`node`, `npm`, `curl`, `socat` y `openssl`. **Si falta un cliente, la
suite falla**: un cliente ausente no es un verde.

En una máquina sin red externa, el recorrido **no se salta**: la red
externa se cierra *dentro* del recorrido, con el proxy apuntando a un
puerto muerto y el bucle local abierto. Los clientes solo hablan con el
despliegue, que está en `127.0.0.1`.

```sh
HTTP_PROXY=http://127.0.0.1:9 HTTPS_PROXY=http://127.0.0.1:9 \
NO_PROXY=127.0.0.1,localhost cargo test --test hsp381_approved_stack_it
```

> **Un límite honesto.** `fetch` de Node **no lee** el proxy del entorno
> salvo que se le pida (`node --use-env-proxy`). El recorrido lo pide
> explícitamente, y por eso la afirmación «red externa cerrada» es
> cierta también para el consumidor MCP. Un `npm` que se fuera de la
> máquina y **no** aceptara el proxy, su afirmación de air-gap no
> sobreviviría a la prueba.

## 8. El recorrido en un agent harness

Lo mismo, desde un agente. La forma **no** es un orquestador nuevo: es un
harness que abre un despliegue efímero y deja que los clientes hagan su
trabajo.

```sh
# 1. Un despliegue efímero (el harness de `tests/support`).
# 2. Publicar las tres piezas y
# 3. Caminar el ejemplo con los tres clientes.
# 4. Preguntar al catálogo.
# 5. Revocar y medir qué cambia.
```

Cuatro reglas para un harness que use este recorrido:

1. **Cada cliente, su sandbox.** `HOME`, caché, directorio de estado y
   fichero de configuración propios por cliente: es lo que hace que la
   segunda vuelta empiece con la caché limpia, y lo que hace comparables
   dos ejecuciones.
2. **La credencial solo por el canal del cliente.** `.netrc` en `0600`
   para `mise`, configuración de cliente para `apm`, cabecera `Bearer`
   para HTTP. Nunca en el manifiesto, el lockfile ni los argumentos.
3. **Nada que venga de un descriptor, de un manifiesto o de una skill se
   ejecuta.** Se instala y se **verifica** por digest. La verificación es
   la prueba; ejecutar el contenido descargado no lo sería.
4. **Lo que no se puede medir, se declara.** Si un cliente necesita red
   externa, el recorrido lo dice y la afirmación de air-gap **no** se
   cierra. Un `NOT_RUN` declarado vale más que un verde falso.

## 9. Lo que este recorrido no es

- **No es un orquestador.** No coordina Descriptor, ni inventa un grafo,
  ni decide qué se ejecuta: encadena superficies que ya existen.
- **No instala modelos ni MCP remotos.** Solo descarga y verifica bytes
  versionados.
- **No es una suite nueva que repita las demás.** Reutiliza los oráculos
  de cliente que ya existen (los de `mise`, los de `apm` y los del
  consumidor MCP) y solo mide lo que ellos no miden: el camino completo y
  la revocación.

## 10. Referencia rápida

| Pieza | Fichero | Superficie de Hodei | Cliente |
| --- | --- | --- | --- |
| release | `mise.toml`, `mise.lock` | Raw hosted | `mise` |
| skill | `apm.yml`, `apm.lock.yaml` | dialecto APM | `apm` |
| descriptor | `mcp/server.json` | subregistro MCP v0.1 | cliente del contrato |
| recorrido | `tests/hsp381_approved_stack_it.rs` | todas | los tres |
| ejemplo | `examples/uni-approved-stack/` | — | — |
