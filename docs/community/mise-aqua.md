# Catálogo Aqua privado servido por Hodei

Esta guía describe cómo consumir una receta Aqua privada con `mise` desde
un repositorio **Raw hosted**. Aqua aporta la receta; Hodei sirve tanto el
`registry.yaml` curado como las releases binarias. No se crea un formato de
paquetes nuevo ni se emula la API de GitHub.

La receta `type: http` apunta directamente a rutas Raw de Hodei. La versión
se fija en `mise.toml` y `mise.lock`; el checksum SHA-256 se descarga desde
el sidecar de la release y lo verifica `mise`. La ruta de instalación no
necesita resolver versiones mediante GitHub.

La misma proyección sirve para una herramienta **de un tercer autor**: lo que
cambia es el `name` —la identidad real del paquete— y de dónde vienen los
bytes. La sección «Herramienta externa real» lo recorre con
`rhysd/actionlint`.

## Publicar catálogo y release

Se publica el registro estático en `aqua/registry.yaml` y la release bajo
`mise/{herramienta}/{versión}/`:

```text
aqua/registry.yaml
mise/hodei-hello/1.0.0/hodei-hello-1.0.0-linux-x64.tar.gz
mise/hodei-hello/1.0.0/hodei-hello-1.0.0-linux-x64.tar.gz.sha256
```

El `{herramienta}` de la ruta es el `name` de la receta, y el `name` puede
llevar barras —`example.com/hodei/hello`—, en cuyo caso el directorio es
anidado:

```text
mise/example.com/hodei/hello/1.0.0/hodei-hello-1.0.0-linux-x64.tar.gz
mise/example.com/hodei/hello/1.0.0/hodei-hello-1.0.0-linux-x64.tar.gz.sha256
```

La receta debe declarar una URL Hodei y el checksum de esa misma release:

```yaml
packages:
  - type: http
    name: hodei-hello
    description: Herramienta interna
    url: "https://artifacts.example/repository/tools/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz"
    files:
      - name: hodei-hello
        src: "hodei-hello-{{.Version}}/bin/hodei-hello"
    supported_envs:
      - linux
      - amd64
    checksum:
      type: http
      url: "https://artifacts.example/repository/tools/mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz.sha256"
      algorithm: sha256
      file_format: regexp
      pattern:
        checksum: '^\b([A-Fa-f0-9]{64})\b'
        file: '^\b[A-Fa-f0-9]{64}\b\s+(\S+)$'
```

El sidecar usa el formato de `sha256sum`:

```text
<digest-sha256>  hodei-hello-1.0.0-linux-x64.tar.gz
```

Publica el manifiesto y cada release con el flujo Raw habitual, declarando
el digest SHA-256 del cuerpo en `x-checksum-sha256`. Las rutas de releases
son inmutables salvo que la configuración del repositorio permita
explícitamente reemplazos. Si el repositorio usa el canal *trusted*, también
hay que promocionar los digests del manifiesto, el tarball y el sidecar; la
lista `versions.txt` de Hodei es una proyección para el backend `http` de
`mise`, no sustituye al registro Aqua.

La receta mostrada se publica en `aqua/registry.yaml` como manifiesto curado.
Lo que se sirve en ese path no es el manifiesto literal, sino su **proyección**:
Raw Hosted lo valida y lo reescribe en el momento de servirlo. El YAML se
**vuelve a serializar**, así que los comentarios y el formato del manifiesto
publicado se pierden: lo que se sirve es el mismo contenido, no los mismos
bytes. Y el documento que se sirve se **reconstruye**: lleva **una sola
clave**, `packages`, con la proyección de las recetas. Las demás claves de
primer nivel del manifiesto publicado —las que el cliente no lee— no viajan.
Las reglas son estas:

- Solo recetas `type: http`, con `name` único.
- **El `name` puede llevar barras.** El nombre es la **identidad** del
  paquete en el catálogo, y `owner/repo` es la forma con la que el cliente
  nombra un paquete que no es una herramienta propia. El nombre se lee como
  **segmentos** separados por `/`, y cada segmento tiene que ser un nombre
  que un camino pueda sostener:
  - ningún segmento vacío: `owner//repo`, `/owner` y `owner/` se rechazan;
  - ningún segmento igual a `.` o a `..`: se rechazan, y con ellos todo
    recorrido hacia arriba;
  - dentro de un segmento, solo letras, dígitos, `-`, `_` y `.`.
  Un nombre de una sola palabra —`hodei-hello`— sigue admitido. La
  defensa contra el recorrido no es una comprobación frágil de `..` sobre
  la URL —`url::Url::parse` normaliza los segmentos—: es la validación del
  nombre por segmentos **más** la reconstrucción de la URL servida, que se
  arma con los segmentos ya validados.
  Con un nombre con barras, la release se publica en un directorio anidado:
  `mise/{host}/{owner}/{repo}/{versión}/`, y la ruta servida sigue siendo
  `/repository/{repositorio}/mise/{name}/...`.
- **Allowlist de claves, recursiva.** Cada clave de la receta, y cada clave de
  los mapas que anida —`checksum`, `checksum.pattern`, `files`, `vars`,
  `format_overrides`, `replacements`—, tiene que estar admitida en
  su nivel. Una clave que no lo está rechaza la receta. La lista es una
  *allowlist* y no una *denylist* a propósito: una
  denylist tendría que nombrar todas las claves que el cliente pudiera usar
  para salirse, y esa lista crece con el cliente —la clave que motivó la
  regla, `github_artifact_attestations`, hace que `mise` verifique las
  atestaciones del artefacto contra `api.github.com`, y nada en el nombre lo
  dice—. Una allowlist solo tiene que saber lo que **sí** se admite, y es
  cerrada por construcción: una clave que el cliente aprenda a leer mañana
  está rechazada hoy, sin que nadie tenga que enterarse.
  Las claves rechazadas en **todos** los niveles son `repo_owner`, `repo_name`
  (la identidad del paquete en GitHub), `version_source` (dónde se leen las
  versiones), `cosign`, `slsa_provenance`, `minisign` y
  `github_artifact_attestations` (la verificación del artefacto contra un
  tercero), y cualquier clave desconocida.
  `overrides` y `version_overrides` se rechazan también, aunque el cliente las
  lea: cada *override* es un paquete completo, con su propia `url` y su propio
  `checksum`, y la proyección solo reescribe la `url` y el sidecar de la
  receta de primer nivel. La `url` de un *override* se comprobaría solo por
  origen —esquema, host y puerto—, y podría apuntar a otro repositorio del
  mismo despliegue, sin la comprobación de sidecar ni de release servible
  que sí pasa la receta de primer nivel. En este perfil —`type: http`, URL
  explícita y versión fijada— no aportan nada.
  `crate` se rechaza porque en `mise` 2026.8.6 no es una clave de `AquaPackage`:
  el cliente no la lee, y admitirla sería ampliar la superficie aceptada sin
  motivo.
- **Claves obligatorias por forma.** El cliente parsea el registro **entero**,
  y no receta a receta: un nodo al que le falte una clave que su *struct*
  declara sin valor por defecto dejaría al consumidor sin catálogo. Se
  rechazan las recetas con un `files` sin `name`, un `vars` sin `name`, un
  `checksum.pattern` sin `checksum`, y un `format_overrides` sin `goos` o sin
  `format`.
- **Contención de las URL en toda la receta.** Todo texto que lleve un
  esquema es una URL, y tiene que ser la del **origen público configurado**
  del despliegue (`public_url.public_base_url`): mismo esquema, mismo host y
  mismo puerto efectivo —`https://host` y `https://host:443` son el mismo
  sitio—; sin credenciales, sin query y sin fragmento. La comparación es
  recursiva: también cuenta la URL que se esconde dentro de un
  `replacements` de la receta o de un `replacements` de un `checksum`.
  Si el despliegue no declara ese origen, el manifiesto no se sirve: no se
  refleja el `Host` de la petición.
- La URL del artefacto y la del sidecar deben apuntar, además, al mismo
  repositorio y a `mise/{herramienta}/`.
- El sidecar debe ser **la misma ruta del artefacto con el sufijo `.sha256`**,
  y nada más.
- El sidecar debe **corresponder con el artefacto por contenido**: el
  digest que declara es el SHA-256 del tarball que se sirve a su lado
  (formato de `sha256sum`, `<digest>  <fichero>`, o un digest suelto). Un
  sidecar que declara otro digest describe otro fichero, y esa release **no
  se sirve**: la receta no se proyecta y la traza dice por qué.
- La receta se conserva solo si existe **al menos una versión** publicada bajo
  `mise/{herramienta}/` cuyo archivo y cuyo sidecar existen, pasan el gate de
  confianza y se corresponden por contenido. Las versiones se derivan de lo
  publicado; no hay consulta ni sincronización con ningún upstream, y la
  versión de instalación se sigue fijando explícitamente en `mise.toml` y
  `mise.lock`.
- Una receta que no tiene ninguna release servible **no se proyecta**: sale
  del manifiesto y el resto del catálogo se sigue sirviendo. Lo mismo pasa
  con un paquete que tiene demasiadas releases para que el catálogo las liste
  bajo `mise/{herramienta}/`: la receta no está disponible, y el manifiesto
  entero no cae por ello. No hay caché de la proyección: se recalcula en cada
  petición, que es lo que hace que una revocación se vea al instante.
- La proyección **conserva el placeholder `{{.Version}}`**: la URL servida dice
  `.../mise/hodei-hello/{{.Version}}/hodei-hello-{{.Version}}-linux-x64.tar.gz`,
  y es `mise` quien sustituye la versión al instalar. Hodei no fija una versión
  ni hace discovery.
- Una receta inválida hace que el manifiesto **no se sirva** (`404`), con el
  motivo en la traza del servidor.
- El manifiesto está acotado a 1 MiB: por encima de ese tamaño se rechaza
  antes de leerlo y parsearlo.

## Herramienta externa real: la proyección de `rhysd/actionlint`

Las recetas de arriba usan una herramienta del proyecto. La proyección de una
herramienta **de otro autor** tiene una diferencia que conviene ver: la receta
del upstream no es una receta `type: http`.

La receta de `rhysd/actionlint` en el registro Aqua público es de tipo
`github_release`, y lleva la identidad de GitHub del proyecto:

```yaml
packages:
  - type: github_release
    repo_owner: rhysd
    repo_name: actionlint
    asset: actionlint_{{trimV .Version}}_{{.OS}}_{{.Arch}}.{{.Format}}
```

Esa forma **no se proyecta**: `repo_owner` y `repo_name` son claves rechazadas
en todos los niveles, y el manifiesto responde `404`. El motivo es el mismo
que evita el resto de las fugas: con una identidad de GitHub el cliente
pregunta a `api.github.com` por las versiones y descarga el artefacto de
allí. Una receta así es una puerta de salida del despliegue.

La proyección de una herramienta externa es entonces la receta `type: http` de
esa misma herramienta, con **su identidad** —`rhysd/actionlint`—, y con el
release servido por el repositorio Raw de la cuenta:

```yaml
packages:
  - type: http
    name: rhysd/actionlint
    description: Static checker for GitHub Actions workflow files
    url: "https://artifacts.example/repository/tools/mise/rhysd/actionlint/{{.Version}}/actionlint_{{.Version}}_linux_amd64.tar.gz"
    files:
      - name: actionlint
        src: "actionlint"
    supported_envs:
      - linux
      - amd64
    checksum:
      type: http
      url: "https://artifacts.example/repository/tools/mise/rhysd/actionlint/{{.Version}}/actionlint_{{.Version}}_linux_amd64.tar.gz.sha256"
      algorithm: sha256
      file_format: regexp
      pattern:
        checksum: '^\b([A-Fa-f0-9]{64})\b'
        file: '^\b[A-Fa-f0-9]{64}\b\s+(\S+)$'
```

Tres cosas de esa proyección conservan el origen:

- **El nombre del asset es el del upstream.** `actionlint_{{.Version}}_linux_amd64.tar.gz`
  es el nombre con el que el autor publicó su release —para la versión `1.7.12`,
  `actionlint_1.7.12_linux_amd64.tar.gz`— y el mirror lo conserva. El
  artefacto que sale de Hodei se llama como lo llamó el autor.
- **El sidecar es la línea del upstream.** El autor publica junto al release
  un `checksums.txt` con una línea por asset, en formato `sha256sum` —no un
  sidecar por asset—. Esa línea, **tal cual**, es el sidecar del mirror:
  `<digest>  <nombre>`. En producción lo escribe quien publica; en la UAT lo
  materializa el fixture a partir del `checksums.txt` del upstream.
- **El digest es el del upstream.** El digest que Hodei declara al publicar,
  el que el sidecar enuncia y el que `mise.lock` fija son el mismo, y es el
  que el autor publicó.

El consumidor no cambia respecto a una herramienta propia: la versión se fija
en `mise.toml`, `mise.lock` guarda la URL de Hodei y el digest, y una máquina
limpia reinstala con `mise install --locked`.

Una advertencia sobre el `mise.lock`: la receta `type: http` de este perfil
tiene **una sola URL**, la del asset que se sirve. El cliente escribe una
entrada por plataforma —`linux-x64`, `linux-arm64`, `macos-x64`,
`windows-x64`…— y en todas ellas pone **la misma URL y el mismo digest**:
son las claves de plataforma del cliente, no assets distintos verificados en
cada plataforma. El único artefacto verificado es el del asset de la receta
—`linux/amd64` en el ejemplo— y las demás entradas no acreditan nada sobre
esos sistemas.

La **ruta de discovery de versiones no se presupone**: no la hay. Una receta
de este perfil no puede llevar la identidad de GitHub que el cliente necesita
para preguntar a la API, y por eso `mise ls-remote aqua:rhysd/actionlint` no
devuelve ninguna versión y dice por qué:

```text
mise WARN  aqua package rhysd/actionlint does not have repo_owner and/or repo_name.
mise WARN  No versions found for aqua:rhysd/actionlint
```

Los mismos avisos aparecen durante `mise install` y durante `mise lock`, con
la forma `failed to fetch version tags`. **No son fallos**: son el cliente
diciendo que no hay discovery que hacer, y la instalación continúa con la
versión fijada.

La versión fijada y el lockfile son la vía, y son suficientes: la instalación
de este release real se ha ejecutado con la **caché del cliente vacía**.

Lo que esa ejecución **demuestra**, con exactitud, es esto: al proceso `mise`
se le impone un **proxy cerrado** (`127.0.0.1:9`), y el caso comprueba que
**el cliente ni siquiera intenta usarlo** —la dirección del proxy no aparece
en su salida—. Eso prueba que el camino de instalación no necesita una API
externa; **no** es una prueba de ausencia de egreso, porque un cliente que
ignorase las variables de proxy podría salir sin que el caso lo notara. La
ejecución con **denegación por kernel** —un namespace de red sin salida,
`unshare --net`, con el servicio, el guardián y el cliente dentro— sí es una
prueba de ausencia de egreso, y se ha hecho como ejecución de laboratorio de
este caso: **no** es una propiedad que el caso en el repositorio imponga por
sí mismo. El fixture, por su parte, descarga los bytes del release del autor
con red real (`curl` sin proxy impuesto); solo el proceso `mise` va con el
proxy cerrado.

Lo que esta proyección **no** hace: no sincroniza con el origen, no lo firma y
no lo revalida por sí sola. La curación sigue siendo una **publicación manual
en Raw**, y el origen se acredita porque el digest servido **coincide** con el
que el autor publicó —eso lo comprueba la UAT, comparando los bytes con la
lista de checksums del upstream en la ejecución que los descarga; en una
ejecución cacheada, contra la lista cacheada junto a ellos—, no porque exista
un registro de procedencia firmado. Quien publica decide, en cada release,
qué bytes y qué digest se declaran; el gate de confianza y la inmutabilidad de
las rutas son lo que impide cambiarlos después.

La UAT que lo cubre es
`a_real_external_tool_is_installed_locked_and_reinstalled_by_its_own_recipe`
en `tests/raw_conformity_uat.rs`, con `mise` 2026.8.6 real —**la versión del
cliente se comprueba, no se supone**: el caso falla si el `mise` instalado no
es esa versión.

Los bytes del release se toman **una vez** del upstream y se dejan en
`target/uat/hsp377-aqua-upstream/` —o en el directorio que diga
`HODEI_AQUA_UPSTREAM_DIR`— para las ejecuciones siguientes. En la ejecución
que los descarga, el SHA-256 de los bytes se compara con el que el autor
publicó antes de servirlos. En una ejecución que los toma **de la caché**, la
comparación es contra la lista de checksums cacheada junto a ellos, y **no**
contra el upstream de ese momento: la procedencia **no** queda revalidada
contra el autor, y el informe de la UAT dice en cada ejecución si los bytes
vinieron de la red o de la caché.

### Cuándo la acreditación no se ejecuta

La UAT necesita los bytes del release del upstream, y hay dos maneras de
tenerlos: la **caché** de una ejecución anterior —`target/uat/hsp377-aqua-upstream/`,
o el directorio que diga `HODEI_AQUA_UPSTREAM_DIR`— o la **red**. En un
entorno sin red y sin caché sembrada, la acreditación **no se ejecuta**: no
es un fallo del registro —la suite no falla— y tampoco es un caso verde.

Lo que queda es un `NOT_RUN` con su razón, en los tres sitios donde se
puede mirar:

- el **informe del laboratorio** (`target/uat/raw-conformity-uat.json`)
  cuenta `not_run: 7`, `green: false` y `complete: false`: un caso omitido
  no es un caso verde;
- el **informe de conformidad** (`target/uat/raw-conformity.md`) lleva la
  fila de cada caso con `NOT RUN` y el motivo. Ese informe solo tiene dos
  palabras —`PASS` y `FALLO`— y `FALLO` es su manera de decir *no
  acreditado*: la fila dice que lo que pasó es que el caso **no corrió**;
- la **salida** de la suite imprime la misma línea.

Para ejercitarlo, siembra la caché:

```sh
mkdir -p target/uat/hsp377-aqua-upstream
curl -fsSL -o target/uat/hsp377-aqua-upstream/actionlint_1.7.12_linux_amd64.tar.gz \
  https://github.com/rhysd/actionlint/releases/download/v1.7.12/actionlint_1.7.12_linux_amd64.tar.gz
curl -fsSL -o target/uat/hsp377-aqua-upstream/actionlint_1.7.12_checksums.txt \
  https://github.com/rhysd/actionlint/releases/download/v1.7.12/actionlint_1.7.12_checksums.txt
```

Un directorio equivalente en `HODEI_AQUA_UPSTREAM_DIR` sirve igual. Con la
caché sembrada —o con red— el caso corre entero y el informe del laboratorio
vuelve a estar verde.

## Configurar mise

Fija la raíz del registro —el directorio que contiene `registry.yaml`, no la
URL del propio fichero— y deshabilita los fallbacks relevantes:

```toml
[settings]
aqua.registries = ["https://artifacts.example/repository/tools/aqua/"]
aqua.baked_registry = false
registry_floating = false

[tools]
"aqua:hodei-hello" = "1.0.0"
```

El nombre del `[tools]` es el `name` de la receta, con sus barras cuando las
tiene: `"aqua:example.com/hodei/hello" = "1.0.0"`.

Con una versión fijada, instala y genera el lockfile:

```sh
mise trust .
mise install
mise exec aqua:hodei-hello -- hodei-hello --version
mise lock
```

Conserva `mise.lock` junto al `mise.toml`. En una máquina limpia, vuelve a
instalar desde ese lockfile:

```sh
mise trust .
mise install --locked
```

No uses `mise ls-remote aqua:hodei-hello` como fuente de versiones para
esta receta. La versión se elige y revisa al actualizar el proyecto, no se
resuelve dinámicamente desde GitHub.

## Credenciales

`mise` 2026.8.6 usa `.netrc` para autenticar las peticiones HTTP de esta
receta. El password es el mismo token Hodei Bearer; Raw acepta el transporte
Basic de ese cliente y lo pasa por el verificador, Cedar y auditoría
existentes. No es una credencial distinta ni una autorización adicional.

Guarda el fichero fuera del repositorio y limita sus permisos:

```text
machine artifacts.example
login hodei
password <token-bearer>
```

```sh
chmod 600 ~/.netrc
```

El token no debe aparecer en `mise.toml`, `mise.lock`, URLs, argumentos ni
logs. No incrustes credenciales en la URL del registry.

## El aviso `invalid aqua tool` de mise 2026.8.6

El cliente `mise` 2026.8.6 —la versión con la que se certifica esta guía—
escribe en `stderr` un aviso como este al resolver un paquete Aqua cuyo
nombre **no tiene forma `owner/repo`**:

```text
mise WARN invalid aqua tool: hodei-hello
```

No es un defecto de Hodei ni del registro: es un defecto del cliente,
[jdx/mise#15037](https://github.com/jdx/mise/issues/15037), corregido en
`mise` v2026.10.22. El aviso depende **solo de la forma del nombre**, no de
la validez de la receta: un paquete con nombre `owner/repo` no avisa, y uno
con nombre de una sola palabra avisa aunque la receta sea correcta.

El mismo camino del cliente tiene una segunda consecuencia, y esta sí importa
al elegir el nombre. Con un nombre de una sola palabra, `mise` busca esa
palabra en **su propio** catálogo de herramientas conocidas y, si la conoce,
**sustituye el identificador** por el de esa herramienta: `node` pasa a ser
`aqua:nodejs/node`. Ese paquete no está en el catálogo privado, y la
instalación falla contra un paquete que nadie pidió. Si el cliente no conoce
la palabra, conserva el identificador y el paquete se resuelve en el
catálogo privado por su nombre, con el aviso como ruido. Por eso la forma
con barras no es solo la que silencia el aviso: es la que deja el
identificador intacto.

La proyección de Hodei admite **nombres con barras**, y esa es la forma que
silencia el aviso. El contrato de nombres es este:

- el nombre es una secuencia de **segmentos** separados por `/`;
- ningún segmento puede estar vacío, y el nombre no empieza ni acaba por `/`;
- ningún segmento puede ser `.` ni `..`;
- dentro de un segmento, solo letras, dígitos, `-`, `_` y `.`.

Valen, por tanto, `owner/repo`, `host/owner/repo` y también
`example.com/hodei/hello`. **No** valen `owner//repo`, `/owner`, `owner/`,
`a/../b` ni `a/./b`: una receta con uno de esos nombres se rechaza, y el
manifiesto responde `404`. El nombre de una sola palabra —`hodei-hello`—
sigue admitido y sigue funcionando, con el aviso del cliente como ruido
esperado, mientras no coincida con el nombre de una herramienta que `mise`
conozca: en ese caso el cliente sustituye el identificador y busca otro
paquete.

Un nombre con barras tiene una consecuencia práctica: la release se publica
en un directorio **anidado**, y la ruta del artefacto lleva los mismos
segmentos:

```text
mise/example.com/hodei/hello/1.0.0/hodei-hello-1.0.0-linux-x64.tar.gz
mise/example.com/hodei/hello/1.0.0/hodei-hello-1.0.0-linux-x64.tar.gz.sha256
```

Y el consumidor lo nombra así:

```toml
[tools]
"aqua:example.com/hodei/hello" = "1.0.0"
```

El aviso no impiden la instalación: `mise` resuelve la receta, descarga el
artefacto desde la URL de Hodei, verifica el checksum contra el sidecar y
instala. El `mise.lock` conserva la URL y el digest, que es la prueba de que
la instalación es la aprobada. Con un nombre con barras, el aviso **no llega
a escribirse**: es la forma que el cliente espera.

## Límites y garantías

- El checksum acredita que el archivo descargado coincide con el sidecar
  declarado por quien publica; por sí solo no autentica al publicador. La
  autorización Raw/Cedar y, cuando aplique, el canal *trusted* deciden qué
  contenido se sirve.
- La proyección comprueba además que el sidecar **corresponde con el
  artefacto** por contenido: el digest que declara es el del tarball que se
  sirve a su lado. Un sidecar que describe otro fichero hace que su release
  no se sirva, aunque el manifiesto se siga sirviendo; y si ninguna release
  de la receta es servible, la receta **sale del manifiesto proyectado** y el
  cliente recibe un catálogo sin esa herramienta.
- La curación es una **publicación manual en Raw**: no hay sincronización con
  el origen, ni firma de origen, ni revalidación automática. El origen de un
  release ajeno se acredita porque el digest servido **coincide** con el que
  el autor publicó, y esa comprobación la hace quien publica —o la UAT—, no el
  servicio. Hodei garantiza la **correspondencia** entre artefacto y sidecar,
  y la **inmutabilidad** de lo publicado; no garantiza que el upstream siga
  publicando lo mismo, ni que el digest publicado sea el que el upstream
  publicaría hoy.
- La proyección es una **allowlist de claves y una contención de URL**, no un
  filtro de palabras: una receta con una clave que el cliente no conoce hoy
  no se proyecta, y una URL escondida tres niveles dentro no llega al
  cliente. El efecto es fail-closed: lo que no está admitido no sale.
- Lo que se sirve es una **proyección**, no el asset publicado byte a byte: el
  YAML se vuelve a serializar, se reescriben las URL y el documento se
  reconstruye con **una sola clave**, `packages`. Los comentarios y el
  formato del manifiesto publicado se pierden, y las demás claves de primer
  nivel no viajan.
- `aqua.baked_registry = false` evita usar el registro integrado como
  fallback. `registry_floating = false` evita recetas flotantes. Mantén la
  versión explícita y el lockfile para no depender de descubrimiento
  dinámico.
- La guía y la UAT de Raw Hosted no certifican automáticamente un
  despliegue Raw Proxy o Group. Esas superficies pueden tener composición y
  política de upstream distintas; la URL de cada receta debe continuar
  apuntando a una ruta Hodei aprobada y sus controles de egress deben
  verificarse por separado.
- No se afirma que cualquier comando o entorno esté *air-gapped*. Una
  instalación fijada puede usar solo registry, artefactos y checksums Hodei;
  demostrar ausencia de egress externo requiere ejecutar esa instalación
  con la red externa efectivamente denegada. En particular, no uses
  `ls-remote` con recetas que puedan activar resolución externa.
- En un repositorio *trusted*, una revocación hace que el digest deje de
  servirse. Revocar los digests de una release **retira su receta del
  manifiesto proyectado** que Hodei sirve: el manifiesto en sí se sigue
  sirviendo mientras su propio digest esté promovido, pero la proyección
  quita la receta cuya release ya no es servible. El consumidor recibe un
  catálogo sin esa herramienta y `mise` falla al instalar, sin instalar
  nada. Esto es distinto del caso en que **el propio manifiesto** no está
  promovido: entonces el manifiesto responde `404` y no hay catálogo que
  servir.
