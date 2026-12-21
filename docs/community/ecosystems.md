# Guías de usuario por ecosistema

Este documento reúne las rutas reales, modalidades soportadas, límites,
configuración segura de credenciales y recetas de cliente para cada ecosistema
que sirve **Hodei Artifacts**.

> **Regla de producción (TLS y firmas):** en producción **siempre** debes
> exponer Hodei detrás de TLS (`public_base_url = "https://..."`) y **nunca**
> desactivar la verificación TLS ni la verificación de firmas/integridad
> (claves GPG en APT/RPM, digests/firmas en OCI y Helm-OCI, `integrity` SRI en
> npm, SHA-1/SHA-256 en Maven y PyPI). Los ejemplos con `http://127.0.0.1:$PORT`
> que aparecen en esta guía son **exclusivos para laboratorio local offline**
> (`localhost` / `127.0.0.1`).

---

## 1. Matriz de capacidades (`GET /api/v1/capabilities`)

La fuente única de verdad de lo que esta versión sirve vive en
[`RepositoryFormat::served()`](../../crates/hodei-catalog/src/model.rs),
[`RepositoryFormat::serves_modes()`](../../crates/hodei-catalog/src/model.rs)
y [`conformance.rs`](../../crates/hodei-catalog/src/conformance.rs), y se
expone en tiempo de ejecución en `GET /api/v1/capabilities`:

| Formato (`wire`) | `hosted` | `proxy` | `group` | Prefijo de ruta HTTP | Notas / límites |
| --- | --- | --- | --- | --- | --- |
| `raw` | Sí | Sí | Sí | `/repository/{repo}/...` | Ver [quickstart.md](quickstart.md) |
| `oci` | Sí | Sí | Sí | `/v2/{repo}/...` | Soporta artefactos OCI y Helm-OCI |
| `maven2` | Sí | Sí | Sí | `/repository/{repo}/...` | Releases inmutables; snapshots reemplazables |
| `npm` | Sí | Sí | Sí | `/npm/{repo}/...` | `unpublish` rechazado; `integrity` SRI verificado |
| `pypi` | Sí | Sí | Sí | `/pypi/{repo}/...` | PEP 503/691/592; límite `max_body_size` + 256 KiB |
| `cargo` | Sí | Sí | Sí | `/cargo/{repo}/...` | Sparse registry (`config.json`); el grupo compone el índice y resuelve cada versión del primer miembro en la precedencia configurada |
| `go` | Sí | Sí | Sí | `/go/{repo}/...` | Grupo resuelve versión completa desde un único miembro |
| `nuget` | Sí | Sí | Sí | `/nuget/{repo}/...` | NuGet v3; el grupo compone ids y versiones desde un único miembro |
| `apt` | Sí | Sí | Sí | `/apt/{repo}/...` | `InRelease`/`Release` + `Release.gpg` + `by-hash` y `/key.asc` (`hosted`/`group`); proxy verificado con clave OpenPGP anclada |
| `rpm` | Sí | Sí | Sí | `/yum/{repo}/...` | Repodata `repomd.xml` + `repomd.xml.asc` + `/key.asc` |
| `terraform` | Sí | Sí | No | `/terraform/{repo}/...` | Network mirror de providers (proxy) y registry privado de módulos (hosted); el mirror solo habla con upstreams que sirvan ese protocolo, y para que `terraform init` instale providers necesita una clave en `[signing]` (URLs de zip firmadas; ver [`configuration.md`](configuration.md) §5.9) |
| `conan` | Sí | Sí | Sí | `/conan/{repo}/...` | Conan 2: recipes y binarios por package id; el proxy resuelve contra el upstream y conserva lo descargado; el grupo compone los miembros y cada revisión la sirve el miembro que la declara (ver [`conan-group.md`](conan-group.md)) |
| `galaxy` | Sí | Sí | Sí | `/galaxy/{repo}/...` | Colecciones de Ansible Galaxy por API v3 (dialecto `ansible-galaxy-v3`); el proxy sigue la redirección firmada del upstream bajo su propia política de egress; el grupo compone los miembros y cada versión de collection la sirve el miembro que la declara (ver [`galaxy-group.md`](galaxy-group.md)) |
| `helm` | Sí | Sí | Sí | `/helm/{repo}/...` | Índice clásico `index.yaml` derivado (hosted por `PUT /helm/{repo}/...`) y proxy espejo con allowlist/SSRF, verificación de digest/`.prov` y caché offline; el grupo compone el índice de sus miembros y cada versión de chart pertenece a un solo miembro (sin `helm push` clásico); Helm OCI sigue sobre `oci` (`/v2/`) |
| `apm` | Sí | Sí | Sí | `/apm/{repo}/...` | APM Registry HTTP API v1 (experimental): proxy que resuelve el documento de versiones y el archivo contra el upstream declarado y conserva el digest y el origen de lo que descarga; paquetes ZIP inmutables con manifiesto `apm.yml`, validados sin ejecutar su contenido |
| `hf` | Sí | Sí | No | `/hf/{repo}/...` | Hosted de modelos: el cliente `hf` real publica con `hf upload` (creación, preupload, batch LFS, bytes en una URL firmada y commit) y resuelve con `hf download --revision <commit>`; el commit es un nombre de 40 hexadecimales que no se mueve, y la revisión solo es visible cuando sus objetos están completos; el proxy de modelos resuelve la revisión contra el hub upstream, fija el commit al que resuelve y comprueba el sha256 (ver [`hf-hosted.md`](hf-hosted.md) y [`hf-proxy.md`](hf-proxy.md)) |

### Límites de tamaño y política de upstream

- **Tamaño máximo de cuerpo (`max_body_size`)**: `10 MiB` (`10 * 1024 * 1024`
  bytes) por defecto en `src/config.rs`, más `256 KiB` de margen de sobre
  multipart (`MULTIPART_ENVELOPE_SLACK`) en `/pypi`, `/cargo`, `/apt`, `/yum`,
  `/go` y `/nuget`.
- **Política de upstream (fail-closed por defecto)**:
  1. Nivel de despliegue (`config` / `HODEI_PROXY__ALLOWED_HOSTS`): `[proxy]`
     `allowed_hosts = [...]`. Si está vacío, el servicio **no sale a la red**
     (modo offline estricto).
  2. Nivel de repositorio (`POST /api/v1/catalog/repositories`): campo
     `settings.upstream` (`id`, `url`, `scopes`, `credential_ref`,
     `require_checksum`, `auth`, `gpg_key_armor`) y `settings.cache`.
- **Grupos**: campo `settings.group.members` con la lista ordenada de claves de
  repositorios miembro.

### Soporte, disponibilidad configurada y evidencia observada (HSP-389)

La respuesta de capacidades y la consola distinguen tres estados que nunca se
tragan entre sí:

1. **Soporte (lo que el código sirve):** la `accreditation` de la celda
   (`native_client`, `protocol_only`, `not_supported`). Es la declaración del
   registro y no cambia por lo que una corrida haya observado.
2. **Disponibilidad configurada (lo que este despliegue declara):** la celda
   `served` y su `unavailable_reason`. Depende del cableado del despliegue.
3. **Evidencia observada (lo que un recibo acredita):** el bloque
   `conformance` de cada celda servida, con el veredicto por caso, la versión
   del cliente y la ruta ejercida. Solo existe cuando el despliegue declara su
   build (`HODEI_DEPLOYMENT_COMMIT`) y lleva un informe de ejecución
   (`HODEI_CONFORMANCE_REPORT`).

La regla del verificador (REV-04) es estricta con el recibo de un caso
**nativo** (uno que mueve un binario cliente real): un `PASS` solo acredita
cliente cuando el recibo nombra al cliente declarado con una
`client_version` compatible (`npm 10.8.1` nombra a `npm`; `pnpm` no) **y** la
`route` que ejerció. Un `PASS` anónimo queda como soporte declarado y el
motivo lo dice en el wire; no se muestra como verificación. Un `NOT_RUN`, un
`FAIL` y el resultado del build de **otro** despliegue nunca verifican. Que
no haya informe es un estado explícito («no verificado»), nunca un bloqueo
universal: el arranque y el listado no dependen del informe. Y el sobre del
informe se cruza con sus propias observaciones antes de que nada verifique:
un informe cuyo sobre nombra un build y cuyas observaciones pertenecen a
otro se contradice a sí mismo, y un informe contradictorio no verifica
nada.

Para la pregunta previa —«¿tiene ya este caso un recibo utilizable para
este build?»— el registro expone `count_verified_observations`: cuenta,
caso a caso, cuántas observaciones grabadas verifican solas para el build
preguntado. Un `NOT_RUN`, un fallo, un pase de otro build o un pase nativo
anónimo no cuentan; el número dice cuántos recibos hay, no que la celda
quede acreditada — ese veredicto sigue siendo de `verify_cell`. Es la
lectura que permite a una revisión no re-ejecutar una garantía cuyo recibo
sigue en pie para una revisión equivalente.

**Límite de lo que el verificador valida (declarado, no prometido):** desde
HSP-396 (F08), la `client_version` de un caso nativo debe nombrar al cliente
declarado **y** decir qué versión corrió — una palabra además del nombre del
cliente con un dígito en ella (`npm 10.8.1` vale; `pnpm 9.1.0` es otro
cliente; `npm unknown` nombra la herramienta y ninguna versión, y no
acredita nada). Y la `route` debe ser una ruta **del formato del caso**: el
wire monta el protocolo de cada formato en su propio prefijo (`/npm/...`,
`/cargo/...`, `/repository/...` para `raw` y `maven2`, `/v2/` para `oci`), y
ese vocabulario vive en `route_prefix_of` (`hodei-catalog`), atado al router
del servicio por una prueba de contrato que rechaza una deriva en silencio.
No hay —y no hace falta— una segunda tabla de rutas esperadas **por caso**:
las rutas no las inventa nadie, las escribe la suite real que corrió el caso,
con la ruta que de verdad ejerció contra el despliegue de su build; el
verificador solo exige que esa ruta viva en el espacio del formato examinado.
Un recibo forjado con una ruta mentirosa sigue exigiendo acceso de build y el
commit exacto del despliegue; con ese acceso, lo firmado del bundle es la
última línea de defensa, no el verificador. La versión del cliente la graba
la suite desde una sonda del binario que corrió (`npm --version`); si la
sonda falla, el recibo sigue diciendo `npm unknown` en vez de callarse — el
cliente es honesto — pero ese recibo ya no acredita evidencia nativa: queda
como lo que es, soporte declarado.

Los recibos de ejecución reales no se inventan: los produce la suite de
cliente real (`tests/hsp111_npm_cli.rs` escribe un `ObservationReport` por
caso en `target/uat/hsp111-npm-receipts/`, con la versión del `npm` que de
verdad corrió y la ruta que ejerció) y el empaquetado de la imagen los funde
en **un solo informe en la raíz del bundle**
(`hodei-artifacts-api-<versión>-<arquitectura>.conformance.json`), hasheado
y firmado con el resto del bundle. La raíz no es un capricho: el verificador
rechaza cualquier ruta de `SHA256SUMS` que lleve `/`, de modo que unos
sidecars en un subdirectorio no sobrevivirían a su propio verificador (hueco
F07 de la reauditoría del 06-12; el informe único es la propuesta preferente
del auditor y la guarda de rutas queda intacta). El manifiesto firmado de la
release nombra el informe junto a los digests del artefacto (sha256 del
tarball y del archive OCI, digest de la imagen) y declara cuántas
observaciones lleva: ese nombre firmado **es** el vínculo entre lo que corrió
y lo que se distribuye (hueco F09, el mínimo verificable de la cadena), y
`verify-release.sh` lo comprueba: toda observación del informe debe
pertenecer al build que el manifiesto declara, un informe de otro build no es
la evidencia de este artefacto, un caso observado dos veces no verifica nada
y un manifiesto que cuente observaciones que el informe no lleva se rechaza.
El informe lleva solo las observaciones de **este** build: un recibo de otro
commit se queda fuera y el log del empaquetado lo dice. Desde HSP-593 el
empaquetado escanea todos los directorios `target/uat/*-receipts/` que las
suites escriben —no solo el de npm— y atribuye cada observación contra el
manifiesto de casos declarados que la prueba de matriz (`hsp142`) rinde
desde el mismo registro Rust: solo viajan las observaciones de un caso
declarado, con el cliente nativo y la ruta que ese caso declara. Un recibo
de otro cliente, de otra ruta o de un caso no declarado se queda fuera y el
log lo dice por observación; sin manifiesto de declarados no se atribuye
nada y la release viaja sin informe, declarándolo. Si el árbol no grabó
recibos de este build, el manifiesto lo declara (`"report": null`) y la
verificación lo imprime como `NOT_RUN`: una release sin informe es una
release explícitamente no verificada, nunca una rota. Lo que queda **fuera**
de esta cadena se declara, no se finge: el consumo acreditado desde el
despliegue real —que lo que corre en el clúster es exactamente este digest—
pertenece al evolutivo Distribution & Deployment. La imagen publica además
su revisión completa como label OCI `org.opencontainers.image.revision` y
como valor por defecto de `HODEI_DEPLOYMENT_COMMIT` (misma origen, un solo
`ARG`).

---

## 2. Recetas por ecosistema

### Maven 2 (`maven2`)

- **Estado:** `VERIFIED` (ejercitado por `tests/hsp243_user_guides.rs`, `tests/hsp109_maven_e2e.rs` y, con el cliente real, `tests/hsp288_native_guides.rs`)
- **Versión de cliente:** Apache Maven `3.9+` (verificado con `mvn` 3.9.9, HSP-288)
- **Política de upstream:** `proxy.allowed_hosts` + `settings.upstream` (`id`, `url`, `scopes`, `require_checksum`)
- **Rutas reales:**
  - `hosted`: `PUT /repository/{repo}/{groupPath}/{artifact}/{version}/{file}` y `GET /repository/{repo}/...`
  - `proxy`: `GET /repository/{repo}/...`
  - `group`: `GET /repository/{repo}/...`
  - Creación de repositorio: `POST /api/v1/catalog/repositories` con `{"name": "doc-maven", "format": "maven2", "mode": "hosted", "settings": {"maven": {"version_policy": "release"}}}`
- **Credenciales seguras:** usa `~/.m2/settings.xml` (permisos `600`) con cabecera `Authorization: Bearer ${env.HODEI_TOKEN}` (nunca en la URL ni en argumentos CLI).

**Ejemplo offline (laboratorio local `127.0.0.1`):**

```bash
# 1. Crear repositorio Maven hosted
curl -sS -X POST "http://127.0.0.1:${PORT}/api/v1/catalog/repositories" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{"name":"doc-maven","format":"maven2","mode":"hosted","settings":{"maven":{"version_policy":"release"}}}'

# 2. Publicar POM y JAR
curl -sS -X PUT "http://127.0.0.1:${PORT}/repository/doc-maven/com/acme/demo/1.0.0/demo-1.0.0.pom" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  --data-binary @demo-1.0.0.pom

curl -sS -X PUT "http://127.0.0.1:${PORT}/repository/doc-maven/com/acme/demo/1.0.0/demo-1.0.0.jar" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  --data-binary @demo-1.0.0.jar

# 3. Descargar y comprobar digest
curl -sS -H "Authorization: Bearer ${HODEI_TOKEN}" \
  "http://127.0.0.1:${PORT}/repository/doc-maven/com/acme/demo/1.0.0/demo-1.0.0.jar" \
  -o downloaded.jar
sha256sum demo-1.0.0.jar downloaded.jar
```

**Ejemplo con cliente nativo (`mvn`, laboratorio local `127.0.0.1`):** publica y resuelve con el propio Maven; parte de `demo-1.0.0.pom` y `demo-1.0.0.jar` en el directorio actual y del repositorio `doc-maven` creado en el paso 1. `tests/hsp288_native_guides.rs` ejecuta este bloque tal cual.

```bash
# Credencial en un settings.xml local con permisos 600 (nunca en argumentos)
printf '<settings><servers><server><id>hodei</id><configuration><httpHeaders><property><name>Authorization</name><value>Bearer %s</value></property></httpHeaders></configuration></server></servers></settings>' "${HODEI_TOKEN}" > settings.xml
chmod 600 settings.xml

# Publicar POM y JAR con mvn deploy-file
mvn -B -s settings.xml org.apache.maven.plugins:maven-deploy-plugin:3.1.2:deploy-file \
  -Dfile=demo-1.0.0.jar -DpomFile=demo-1.0.0.pom -DrepositoryId=hodei \
  -Durl="http://127.0.0.1:${PORT}/repository/doc-maven"

# Resolver con mvn dependency:get (queda en el repositorio local) y comparar bytes
mvn -B -s settings.xml org.apache.maven.plugins:maven-dependency-plugin:3.6.1:get \
  -Dartifact=com.acme:demo:1.0.0 -Dtransitive=false \
  -DremoteRepositories="hodei::default::http://127.0.0.1:${PORT}/repository/doc-maven"
cmp demo-1.0.0.jar "${HOME}/.m2/repository/com/acme/demo/1.0.0/demo-1.0.0.jar"
```

---

### npm (`npm`)

- **Estado:** `VERIFIED` (ejercitado por `tests/hsp243_user_guides.rs`, `tests/hsp111_npm_e2e.rs` y, con el cliente real, `tests/hsp288_native_guides.rs`; el **proxy directo** con `npm` real está acreditado en HSP-361 por `tests/hsp111_npm_cli.rs`)
- **Versión de cliente:** `npm` `10+` (verificado con `npm` 11.12.1, HSP-288; acreditación del proxy directo con `npm` 11.12.1, HSP-361)
- **Política de upstream:** `proxy.allowed_hosts` + `settings.upstream` (`id`, `url`, `scopes`, `require_checksum`)
- **Rutas reales:**
  - `hosted`: `PUT /npm/{repo}/{package}` (con `@scope%2fpkg` para paquetes con scope), `GET /npm/{repo}/{package}`, `GET /npm/{repo}/{package}/-/{tarball}`
  - `proxy`: `GET /npm/{repo}/{package}` y `GET /npm/{repo}/{package}/-/{tarball}` (instalación con `npm install`, HSP-361)
  - `group`: `GET /npm/{repo}/...`
  - Creación: `POST /api/v1/catalog/repositories` con `{"name": "doc-npm", "format": "npm", "mode": "hosted"}`
- **Credenciales seguras:** en `.npmrc` usa `//artifacts.example.com/npm/doc-npm/:_authToken=${HODEI_TOKEN}` con permisos `600` (mantén TLS activo en producción; no uses `strict-ssl=false`).
- **Límite de la acreditación del proxy (HSP-361):** el recorrido `npm install` contra el proxy directo (`/npm/{repo}/`) se ejecutó contra un **upstream local de laboratorio** (fixture controlada con paquete scoped `@acme/proxy-widget@1.0.0`), no contra `registry.npmjs.org`: identidad de paquete/versión y `dist.integrity`/`dist.shasum` conservados, autorización y reserva de namespace aplicadas, escrituras cliente rechazadas (`405`), segunda instalación con caché cliente vacía y upstream bloqueado servida desde la caché del proxy, y fallo cerrado (`502`) cuando el tarball del upstream no coincide con el `integrity`/`shasum` declarado en el packument. No se declara conformidad con el upstream público real.

**Ejemplo offline (laboratorio local `127.0.0.1`):**

```bash
# 1. Crear repositorio npm hosted
curl -sS -X POST "http://127.0.0.1:${PORT}/api/v1/catalog/repositories" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{"name":"doc-npm","format":"npm","mode":"hosted"}'

# 2. Publicar paquete con scope (@acme/demo 1.0.0)
curl -sS -X PUT "http://127.0.0.1:${PORT}/npm/doc-npm/@acme%2fdemo" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: application/json" \
  --data-binary @npm-publish-payload.json

# 3. Consultar packument y descargar tarball
curl -sS -H "Authorization: Bearer ${HODEI_TOKEN}" \
  "http://127.0.0.1:${PORT}/npm/doc-npm/@acme%2fdemo"

curl -sS -H "Authorization: Bearer ${HODEI_TOKEN}" \
  "http://127.0.0.1:${PORT}/npm/doc-npm/@acme/demo/-/demo-1.0.0.tgz" \
  -o demo-1.0.0.tgz
```

**Ejemplo con cliente nativo (`npm`, laboratorio local `127.0.0.1`):** publica e instala con el propio `npm`; parte del directorio `demo-npm/` (con `package.json` de `@acme/demo` 1.0.0) y del repositorio `doc-npm` creado en el paso 1. `tests/hsp288_native_guides.rs` ejecuta este bloque tal cual.

```bash
# Credencial en un npmrc local con permisos 600 (nunca en argumentos)
printf 'registry=http://127.0.0.1:%s/npm/doc-npm/\n//127.0.0.1:%s/npm/doc-npm/:_authToken=%s\n' "${PORT}" "${PORT}" "${HODEI_TOKEN}" > npmrc
chmod 600 npmrc

# Publicar con npm publish
npm publish ./demo-npm --userconfig ./npmrc

# Instalar en un proyecto consumidor (npm verifica el integrity SRI)
mkdir -p consumer
(cd consumer && npm install @acme/demo@1.0.0 --userconfig ../npmrc)
test -f consumer/node_modules/@acme/demo/package.json
```

---

### PyPI (`pypi`)

- **Estado:** `VERIFIED` (ejercitado por `tests/hsp243_user_guides.rs`, `tests/hsp112_pypi_e2e.rs` y, con los clientes reales, `tests/hsp288_native_guides.rs`; el **proxy directo** con `pip` real está acreditado en HSP-357 por `tests/hsp112_pypi_e2e.rs`)
- **Versión de cliente:** `pip` `24+` / `twine` `5+` (verificado con `pip` 26.1.2 y `twine` 7.0.0, HSP-288; acreditación del proxy directo con `pip` 26.1.2, HSP-357)
- **Política de upstream:** `proxy.allowed_hosts` + `settings.upstream` (`id`, `url`, `scopes`, `require_checksum`)
- **Rutas reales:**
  - `hosted`: `POST /pypi/{repo}/` (multipart `:action=file_upload`, `sha256_digest`, `content`), `GET /pypi/{repo}/simple/{project}/`, `GET /pypi/{repo}/files/{project}/{filename}`
  - `proxy`: `GET /pypi/{repo}/simple/...` y `GET /pypi/{repo}/files/{project}/{filename}` (descarga con `pip download`, HSP-357)
  - `group`: `GET /pypi/{repo}/simple/...`
  - Límite de carga: `max_body_size` (10 MiB) + `256 KiB` de margen multipart.
- **Credenciales seguras:** en `~/.pypirc` o variables de entorno `TWINE_USERNAME=__token__` y `TWINE_PASSWORD=${HODEI_TOKEN}` con URL `https://` en producción.
- **Límite de la acreditación del proxy (HSP-357):** el recorrido `pip download` contra la Simple API del proxy directo se ejecutó contra un **upstream local de laboratorio** (fixture controlada), no contra `pypi.org`: hash del índice verificado por `pip`, `requires-python` y `yanked` respetados, segunda descarga con caché de cliente vacía y upstream caído servida desde la caché del proxy, y fallo cerrado cuando el upstream entrega bytes distintos de los que su índice anuncia. No se declara conformidad con el upstream público real.

**Ejemplo offline (laboratorio local `127.0.0.1`):**

```bash
# 1. Crear repositorio PyPI hosted
curl -sS -X POST "http://127.0.0.1:${PORT}/api/v1/catalog/repositories" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{"name":"doc-pypi","format":"pypi","mode":"hosted"}'

# 2. Subir distribución wheel vía multipart
SHA256=$(sha256sum demo_pkg-1.0.0-py3-none-any.whl | awk '{print $1}')
curl -sS -X POST "http://127.0.0.1:${PORT}/pypi/doc-pypi/" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -F ":action=file_upload" \
  -F "protocol_version=1" \
  -F "name=demo-pkg" \
  -F "version=1.0.0" \
  -F "metadata_version=2.1" \
  -F "sha256_digest=${SHA256}" \
  -F "content=@demo_pkg-1.0.0-py3-none-any.whl"

# 3. Consultar índice Simple (PEP 503)
curl -sS -H "Authorization: Bearer ${HODEI_TOKEN}" \
  "http://127.0.0.1:${PORT}/pypi/doc-pypi/simple/demo-pkg/"

# 4. Descargar el wheel y comprobar que son los mismos bytes
curl -sS -H "Authorization: Bearer ${HODEI_TOKEN}" \
  "http://127.0.0.1:${PORT}/pypi/doc-pypi/files/demo-pkg/demo_pkg-1.0.0-py3-none-any.whl" \
  -o downloaded.whl
cmp demo_pkg-1.0.0-py3-none-any.whl downloaded.whl
```

**Ejemplo con cliente nativo (`twine` + `pip`, laboratorio local `127.0.0.1`):** publica con `twine`, descarga el wheel con `pip download` y compara los bytes; parte de `demo_pkg-1.0.0-py3-none-any.whl` en el directorio actual y del repositorio `doc-pypi` creado en el paso 1. `tests/hsp288_native_guides.rs` ejecuta este bloque tal cual.

```bash
# Credencial en un netrc local con permisos 600 (nunca en argumentos)
printf 'machine 127.0.0.1 login __token__ password %s\n' "${HODEI_TOKEN}" > netrc
chmod 600 netrc

# Publicar con twine (usuario y contraseña por entorno)
TWINE_USERNAME=__token__ TWINE_PASSWORD="${HODEI_TOKEN}" \
  twine upload --non-interactive --repository-url "http://127.0.0.1:${PORT}/pypi/doc-pypi/" \
  demo_pkg-1.0.0-py3-none-any.whl

# Descargar el wheel con pip y comparar bytes con el original
NETRC="${PWD}/netrc" pip download --no-deps --no-cache-dir --disable-pip-version-check \
  --index-url "http://127.0.0.1:${PORT}/pypi/doc-pypi/simple/" -d downloaded demo-pkg==1.0.0
cmp demo_pkg-1.0.0-py3-none-any.whl downloaded/demo_pkg-1.0.0-py3-none-any.whl
```

---

### OCI (`oci`)

- **Estado:** `NOT_RUN` (acreditado en workspace por `oci_push_contract`, `oci_pull_contract`, `oci_index_contract`, `hsp228_oci_proxy`, `hsp229_oci_group`)
- **Versión de cliente:** `docker` `26+` / `podman` `5+` / `oras` `1.2+`
- **Política de upstream:** `proxy.allowed_hosts` + `settings.upstream` (`RepositoryFormat::Oci` sirve `hosted`, `proxy` y `group`; un proxy se crea con `POST /api/v1/catalog/repositories` y `settings.proxy.upstream`, y su salida respeta la lista de hosts permitidos del despliegue)
- **Rutas reales:**
  - `hosted`: `/v2/{repo}/blobs/uploads/`, `/v2/{repo}/blobs/{digest}`, `/v2/{repo}/manifests/{reference}`
  - `group`: `GET /v2/{repo}/manifests/{reference}` y `GET /v2/{repo}/blobs/{digest}`
  - Token endpoint: `/v2/token` (configurable vía `public_base_url`)
- **Credenciales seguras:** `docker login artifacts.example.com` (credenciales almacenadas en credential helper del sistema; en producción siempre HTTPS, nunca `insecure-registries`).

**Ejemplo offline (laboratorio local `127.0.0.1`):**

```bash
# Crear repositorio OCI hosted y comprobar /v2/
curl -sS -X POST "http://127.0.0.1:${PORT}/api/v1/catalog/repositories" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{"name":"doc-oci","format":"oci","mode":"hosted"}'

curl -sS -H "Authorization: Bearer ${HODEI_TOKEN}" \
  "http://127.0.0.1:${PORT}/v2/"
```

---

### Cargo (`cargo`)

- **Estado:** `NOT_RUN` (el grupo de Cargo se acreditó en workspace con el cliente real en `hsp363_cargo_group_cli`, 19/19 tests; la integración y aceptación en el destino autorizado siguen pendientes)
- **Versión de cliente:** `cargo` `1.80+` (sparse registry protocol)
- **Política de upstream:** `proxy.allowed_hosts` + `settings.upstream` se aplican a los miembros `proxy`; el proxy Cargo directo no se sirve. `group` permite componer miembros `hosted` y `proxy` detrás de un único sparse registry.
- **Rutas reales:**
  - `hosted`: `GET /cargo/{repo}/config.json`, `GET /cargo/{repo}/{prefix}/{crate}`, `GET /cargo/{repo}/api/v1/crates/{crate}/{version}/download`, `PUT /cargo/{repo}/api/v1/crates/new`
  - **Group:** expone `config.json`, el índice sparse y las descargas del grupo en las mismas rutas; su `dl` apunta a Hodei y el grupo no publica.
  - Límite de carga: `max_body_size` + `256 KiB`
- **Group y procedencia:** se recorren los miembros en el orden configurado; la primera oferta de una versión determina su índice, checksum, estado `yanked` y bytes. Una oferta duplicada con checksum igual no añade otra versión; un checksum distinto devuelve `409`. Los nombres ya conocidos por un miembro `hosted` quedan reservados frente a miembros `proxy`, y un miembro no legible se omite sin revelar su identidad. La falta de conexión upstream sin copia verificada cuenta como miss y permite probar el siguiente miembro; una respuesta inválida, una denegación del upstream o una discrepancia de digest detiene la resolución. En modo offline solo se sirve una copia verificada.
- **Credenciales seguras:** en `$CARGO_HOME/credentials.toml` (permisos `600`) o variable `CARGO_REGISTRIES_HODEI_TOKEN`.

**Ejemplo offline (laboratorio local `127.0.0.1`):**

```bash
curl -sS -X POST "http://127.0.0.1:${PORT}/api/v1/catalog/repositories" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{"name":"doc-cargo","format":"cargo","mode":"hosted"}'

curl -sS -H "Authorization: Bearer ${HODEI_TOKEN}" \
  "http://127.0.0.1:${PORT}/cargo/doc-cargo/config.json"
```

---

### APM Registry (`apm`)

- **Estado:** `NOT_RUN` (experimental; el `hosted`, el `proxy` y el `group` se acreditaron en el workspace con el cliente real, y la integración y aceptación en el destino autorizado siguen pendientes).
- **Cliente verificado:** `apm` 0.39.2; publicación, instalación y repetición con `--frozen` sobre el servicio real (`tests/hsp371_apm_hosted_it.rs`), instalación de un paquete y de una dependencia versionada a través del proxy (`tests/hsp379_apm_proxy.rs`), e instalación de una raíz interna y de una dependencia de proxy a través del grupo (`tests/hsp382_apm_group.rs`).
- **Rutas reales:**
  - `GET /apm/{repo}/v1/packages/{owner}/{package}/versions`
  - `GET|HEAD /apm/{repo}/v1/packages/{owner}/{package}/versions/{version}/download`
  - `PUT /apm/{repo}/v1/packages/{owner}/{package}/versions/{version}` (solo hosted)
- **Modalidad `proxy`:** el repositorio en modo `proxy` resuelve el documento de versiones y el archivo del paquete contra el upstream que declara su configuración (`settings.upstream`), hablando **el mismo dialecto `apm-registry`**. El upstream probado **no es un marketplace**: es un **segundo Hodei** de este workspace (su modalidad `hosted`, en otra instancia y con otro namespace del grafo) y, para los casos de protocolo, una *fixture* local de contrato. Esta acreditación **no declara compatibilidad con ningún servicio público**, y el dialecto sigue siendo experimental: el protocolo y el comportamiento del cliente pueden cambiar antes de la GA.
  - **Caché:** la separación de los dos tipos es **del dialecto**, no del operador: el documento de versiones es *metadata* (el upstream lo vuelve a publicar cada vez que publica una versión) y el archivo es *content* (inmutable por su digest). Un repositorio en modo `proxy` que **no declare bloque `cache`** se comporta bien: el documento de versiones se revalida en cada lectura (una versión publicada en el upstream después de la primera lectura se ve) y el archivo se trata como inmutable por su digest. El operador puede ajustar la frescura con `settings.cache.ttl` (`metadata_secs`, `content_secs`) y la ventana de la copia con `settings.cache.stale_if_error_secs`; `settings.cache.metadata_paths` **se ignora** en el dialecto `apm` —la clasificación de cada ruta la decide el formato y el operador no puede influarla—, y sigue siendo la palanca de los demás formatos.
  - **Procedencia:** Hodei conserva el digest y el origen de lo que descarga (el recibo nombra el upstream, la URL de origen y el digest). Con el upstream caído, el servicio responde desde su propia caché y lo dice en las cabeceras `x-hodei-cache`, `x-hodei-upstream` y `x-hodei-confirmed-at`.
  - **Credenciales:** la credencial del cliente **no** viaja al upstream. Solo viaja la que declara la configuración del upstream (`credential_ref` → `env:NAME`, leída en el momento y solo para ese origen). Si el operador no autoriza esa variable (`proxy.allowed_credentials`) o el secreto no está, el servicio **no degrada a una petición anónima**: no sale nada hacia el upstream. La denegación es explícita (`502`) **cuando no hay copia en caché**; **cuando la hay**, la revocación no borra lo verificado: el servicio sirve su copia según la ventana `stale_if_error` (la cabecera `x-hodei-cache: stale` lo dice) y el upstream sigue sin recibir nada. Una credencial que el upstream **rechaza** (`401`) sigue el mismo camino que la que falta: **sin copia en caché** el resultado es un `502`; **con copia verificada** y dentro de la ventana `stale_if_error`, el servicio sirve su copia (`200`, `x-hodei-cache: stale`). En ningún caso hay reintento anónimo: el upstream solo recibe peticiones con la credencial que declara la configuración —la que ha rechazado—, y nunca una petición sin `Authorization`.
  - **Alcance y egress:** una ruta fuera de `settings.upstream.scopes` no se pide al upstream (`404` y el upstream no recibe nada); una redirección a **otro origen** se rechaza aunque ese origen esté permitido por la política de salida, y el origen nombrado no recibe nada; el paquete nunca se resuelve contra un origen que no sea el declarado.
  - **Integridad y límites:** el digest que declara el documento de versiones es el que el archivo debe tener —los bytes que no coinciden se retienen en cuarentena y no se sirven— y el paquete se valida con los límites del dialecto **también en la ruta del proxy**, igual que en la de `hosted`. Lo que la ruta del proxy mide de esos límites es el **número de entradas** (un paquete con más de 4.096 entradas se rechaza con `502`); los topes de bytes se comprueban **antes de materializar el archivo en memoria** —un paquete que supera el tope del dialecto o que no cabe en el presupuesto del servicio se rechaza con `413` sin leerlo del CAS—, aunque la descarga al CAS ya haya ocurrido con los topes del servicio y del upstream (ver H3).
  - **Publicación:** el `proxy` no publica. El `PUT` se rechaza con `405` (o con `403` si Cedar deniega antes), nunca con un `404` ambiguo ni con una publicación.
- **Lo que el proxy `apm` no hace (y no está certificado):**
  - **H3 — No hay streaming; la validación sí tiene presupuesto y ocurre una vez.** La ruta de descarga del proxy no sube nada al upstream, pero **no hace streaming**: el archivo se descarga entero, se guarda en el CAS y se **bufferiza en memoria** para validarlo (`verify_package`) y para servirlo (`Body::from`). El tope efectivo de la descarga es el menor entre el techo del servicio (1 GiB) y `settings.upstream.max_bytes`; el límite de 50 MiB del dialecto y el presupuesto de memoria del servicio se comprueban **antes de leer el archivo del CAS** —un exceso es un `413` sin ninguna lectura—, pero después de que la descarga haya guardado los bytes en el CAS: un ZIP enorme se descarga y ocupa el CAS antes de ser rechazado. La validación ocupa el **presupuesto global** de memoria y concurrencia (`upload_budget`, el mismo de la modalidad `hosted`): un archivo en validación reserva sus bytes y un hueco de concurrencia hasta que el worker termina —aunque la petición se cancele a mitad de verificación—, y un presupuesto saturado responde `503` con `Retry-After`. El veredicto de una validación válida queda registrado de forma acotada (4.096 marcas como máximo) y ligado al **digest, a la versión del validador y a la identidad** (`{owner}/{package}@{versión}`): un ZIP manipulado (otro digest), una política de validación nueva (otra versión del validador) o otra identidad nunca heredan la marca. La **autorización y el trust gate** no se cachean: se juzgan en cada petición, antes de cualquier veredicto. En la modalidad `hosted` la descarga sí se transmite por trozos desde el CAS, y la reserva de memoria del `PUT` acompaña al worker de verificación hasta que termina.
  - **H4 — El alcance se comprueba en la ruta que se pide, no en cada salto.** `settings.upstream.scopes` decide qué rutas del dialecto se pueden pedir, y esa comprobación se hace sobre la ruta solicitada. Una redirección **del mismo origen** a una ruta que queda fuera del alcance no se vuelve a contrastar con el alcance (sí se contrasta con la política de salida, que juzga origen, puerto y esquema, no la ruta). Por eso un upstream de confianza que redirija dentro de su propio origen puede llevar al proxy fuera de los alcances declarados.
  - **H5 — El proxy exige exactamente la forma de documento que Hodei escribe.** El documento de versiones del upstream se lee *fail-closed*: `package` con el `owner/name` codificado, y en cada versión `version` como selector válido, `digest` con el prefijo `sha256:` y 64 hexadecimales, `published_at` como cadena y `size_bytes` como número. Cualquier otra forma recibe un `502`. El upstream que se probó es **un segundo Hodei** que escribe ese mismo documento, así que la forma es **circular**: no se declara compatibilidad con ninguna otra implementación del dialecto.
  - **F6 — Un paquete sin versiones publicadas se responde con `200` y una lista vacía.** El documento del upstream está bien formado y no declara ninguna versión: el proxy lo sirve tal cual (`versions: []`), no un `404`. El cliente leería «este paquete no tiene versiones», que es lo que el upstream dice.
- **Modalidad `group`:** el repositorio en modo `group` **compone** los miembros de la cuenta —los que declara `settings.group.members`, en el orden de precedencia— y la regla del dialecto es la **identidad de la versión**: **cada versión la posee un solo miembro**, el primero que la declara. El documento de versiones del grupo compone lo que declaran los miembros, y el archivo de cada versión lo sirve su propietario, con **su** digest y **desde su propio origen** (la respuesta lo nombra en `x-hodei-resolved-from`). Un miembro que declara la misma versión con **otros bytes** es un `409` explícito: los bytes de una versión no pueden depender de qué miembro respondió, y nunca hay sustitución silenciosa. Un paquete que la cuenta ya publica en `hosted` está **reservado**: los miembros `proxy` del grupo no lo resuelven, ni contra el upstream ni desde su caché, y un **namespace reservado** por el grupo (`settings.namespaces.reserved`) tampoco se resuelve desde sus miembros públicos. La reserva se juzga sobre el **primer segmento** del owner —el namespace del dialecto—, como en el resto de formatos: un owner con segmentos (`gitlab.com/acme`) queda bajo la reserva de su primer segmento, y un namespace reservado que contenga `/` **no es declarable**, de modo que la reserva que cubre a ese owner es la de `gitlab.com` y protege también a los demás owners de ese namespace. Un miembro que el principal **no puede leer** se omite sin decir que existe (la respuesta es la misma ausencia que la de un paquete que nadie tiene), un miembro que **falla** detiene la resolución (no degrada a `200` con el contenido de otro), y el grupo **no publica**: el `PUT` es un `405`. Un paquete que **ningún** miembro declara es una **ausencia** (`404`), no un `200` con `versions: []`: el grupo compone, y lo que nadie compone no es un catálogo. La superficie `proxy` de la misma modalidad sí responde `200` con `versions: []` cuando el documento del upstream está bien formado y no declara ninguna versión; en el grupo esa respuesta no cabe, porque el documento es una **composición** y ningún miembro ha compuesto ese paquete. Con el upstream caído, el grupo responde desde lo que el servicio conserva y lo dice en `x-hodei-cache`, `x-hodei-upstream` y `x-hodei-confirmed-at`. La acreditación es con el cliente real `apm` 0.39.2 (`tests/hsp382_apm_group.rs`): el `lockfile` fija el **origen** (el grupo que sirvió el archivo) y el **digest** de cada dependencia, y la instalación se repite con la caché del cliente vacía y el upstream caído.
- **Paquete:** ZIP con `apm.yml` en la raíz y al menos un Agent Skill válido bajo `.apm/skills/{skill}/SKILL.md`. La identidad y versión del manifiesto deben coincidir con la URL. El servidor valida el archivo antes de almacenarlo en el CAS; nunca lo extrae a disco ni ejecuta su contenido. Los ZIP son inmutables: publicar los mismos bytes en la misma versión es idempotente y otros bytes para esa versión se rechazan con `409`; los paquetes inválidos se rechazan con `422`.
- **Límites:** 50 MiB comprimidos; 4.096 entradas; 256 MiB descomprimidos en total y 64 MiB descomprimidos por entrada. El ratio máximo de expansión es 100×, con un suelo de 1 KiB para el tamaño comprimido. El YAML admite hasta 64 KiB, profundidad 8 y 256 claves de mapa y elementos de secuencia en total. En la modalidad `hosted` se comprueban **antes** de guardar el archivo; en la modalidad `proxy` se comprueban **antes de materializarlo en memoria** —los bytes se descargan al CAS primero con los topes del servicio y del upstream, y un exceso se rechaza con `413` sin leerlo del CAS (ver H3)—. El archivo ya validado no se relee ni re-descomprime mientras su veredicto (digest + versión del validador + identidad) siga registrado.
- **Autenticación y TLS:** el cliente envía `Authorization: Bearer` únicamente sobre HTTPS. El servicio no termina TLS: publícalo detrás de un proxy inverso TLS y guarda el token fuera del repositorio.

**Ejemplo con `apm` (cliente experimental):**

```bash
apm experimental enable registries
apm config set registry.corp-main.url "${APM_REGISTRY_URL}" # https://artifacts.example.com/apm/agent-skills
apm config set registry.corp-main.token "${HODEI_TOKEN}"

# Publicar desde el directorio del paquete (apm.yml y .apm/skills/...)
apm publish

# Instalar en el proyecto consumidor; --frozen verifica el lockfile existente.
apm install
apm install --frozen
```

El manifiesto del proyecto consumidor declara el paquete y el registro:

```yaml
name: consumer/app
version: 0.1.0
description: consumes from the registry
dependencies:
  apm:
    - registry: corp-main
      id: acme/web-skills
      version: 1.0.0
registries:
  corp-main:
    url: https://artifacts.example.com/apm/agent-skills
```

---

### NuGet (`nuget`)

- **Estado:** `VERIFIED` para el proxy v3 directo y el hosted con el cliente real. El proxy directo se acredita con `dotnet` 9.0.321 en `tests/hsp120_nuget_e2e.rs`: restore de un paquete empaquetado por el propio SDK a través del proxy (service index + flat container + registration), segunda restore con caché de cliente vacía (`NUGET_PACKAGES` y HOME nuevos) y el puerto del upstream cerrado, servida por la caché del proxy sin tocar el upstream; `dotnet nuget push` contra el proxy rechazado nativamente (405); y un nupkg cuyos bytes no corresponden al digest que declara el upstream retenido por el proxy (502 con `require_checksum`) con fallo nativo de `dotnet restore` y sin instalación en la caché del cliente. La evidencia con comando exacto, versión de cliente, SHA-256, estado y endpoint queda en `target/uat/hsp120-nuget-e2e.json`. El hosted con cliente real vive en `tests/hsp120_dotnet_client.rs` y la composición group en `tests/hsp231_nuget_group.rs`.
- **Versión de cliente:** `.NET SDK` `8.0+` (acreditado con `dotnet` 9.0.321)
- **Política de upstream:** `proxy.allowed_hosts` + `settings.upstream` (`id`, `url`, `scopes`, `require_checksum`). El upstream v3 se descubre por su service index (`PackageBaseAddress` y `RegistrationsBaseUrl`); con `require_checksum` el proxy retiene (502) todo lo que no verifique contra el checksum declarado por el upstream.
- **Alcance y límite de la acreditación:** el recorrido real del cliente se ejecutó contra un upstream v3 fixture local (`127.0.0.1`), no contra `api.nuget.org`: esta acreditación no declara conformidad con el upstream público real.
- **Rutas reales:**
  - `hosted`: `GET /nuget/{repo}/v3/index.json`, `PUT /nuget/{repo}/package/{id}/{version}`, `GET /nuget/{repo}/flatcontainer/{id}/{version}/{id}.{version}.nupkg`, `GET /nuget/{repo}/registrations/{id}/index.json`
  - `proxy`: `GET /nuget/{repo}/...`
  - Límite de carga: `max_body_size` + `256 KiB`
- **Credenciales seguras:** `dotnet nuget add source` con clave API en variable de entorno (`--api-key "${HODEI_TOKEN}"` o `nuget.config` sin secretos en texto plano en Git).

**Ejemplo offline (laboratorio local `127.0.0.1`):**

```bash
curl -sS -X POST "http://127.0.0.1:${PORT}/api/v1/catalog/repositories" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{"name":"doc-nuget","format":"nuget","mode":"hosted"}'

curl -sS -H "Authorization: Bearer ${HODEI_TOKEN}" \
  "http://127.0.0.1:${PORT}/nuget/doc-nuget/v3/index.json"
```

---

### Go (`go`)

- **Estado:** `VERIFIED` con el cliente real para `hosted` y para `proxy` directo, con fixture local (`tests/hsp121_go_e2e.rs`, `tests/hsp121_go_client.rs`, `tests/hsp232_go_group.rs`; upstream público real solo vía `group`, en `tests/hsp300_go_sumdb.rs`)
- **Versión de cliente:** `go` `1.27.4` (la acreditación del proxy directo con caché y upstream apagado se ejecutó con esa versión; requisito mínimo `1.22+`)
- **Política de upstream:** `proxy.allowed_hosts` + `settings.upstream`
- **Límite de acreditación:** la evidencia del proxy directo usa un upstream GOPROXY de laboratorio en `127.0.0.1` (fixture local): no se declara `proxy.golang.org` como upstream acreditado del modo `proxy`; el upstream público real solo está acreditado detrás de un `group` (`hsp300_go_sumdb`). Versiones con letras mayúsculas en prerelease (codificación `!` del propio número de versión) no están ejercitadas por la acreditación.
- **Recorrido acreditado (cliente real):** `go mod download` con `GOPROXY` exclusivo del hub, credencial en `.netrc` `600`, `GOMODCACHE`/`GOCACHE` aisladas y `GOSUMDB=off` con `go.sum` fijado como referencia de integridad (la verificación no se debilita: un zip manipulado en el upstream produce el `SECURITY ERROR` nativo y no deja el módulo poblado). Segunda descarga con la caché del cliente vacía y el upstream apagado (puerto cerrado): la sirve la caché del proxy, con los mismos bytes. El cliente envía las mayúsculas del módulo codificadas en la URL (`%21burnt%21sushi`): la superficie despliega esos escapes y conserva la identidad `!x` del protocolo.
- **Rutas reales:**
  - `hosted`: `PUT /go/{repo}/{module}/@v/{version}.{info|mod|zip}`, `GET /go/{repo}/{module}/@v/list`, `GET /go/{repo}/{module}/@latest`
  - `proxy`: `GET /go/{repo}/{module}/@v/...`
  - `group`: `GET /go/{repo}/{module}/@v/...` (resuelve `.info`, `.mod` y `.zip` de una versión desde un único miembro para preservar `go.sum`)
  - Límite de carga: `max_body_size` + `256 KiB`
- **Credenciales seguras:** en `~/.netrc` (permisos `600`) con token Bearer/basic para `artifacts.example.com` sobre HTTPS.

**Ejemplo offline (laboratorio local `127.0.0.1`):**

```bash
curl -sS -X POST "http://127.0.0.1:${PORT}/api/v1/catalog/repositories" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{"name":"doc-go","format":"go","mode":"hosted"}'

GOPROXY="http://127.0.0.1:${PORT}/go/doc-go" GOSUMDB=off \
  curl -sS -H "Authorization: Bearer ${HODEI_TOKEN}" \
  "http://127.0.0.1:${PORT}/go/doc-go/example.com/hello/@v/list"
```

---

### APT (`apt`)

- **Estado:** `VERIFIED` con cliente `apt-get` real (`apt 2.6.2 (amd64)` en `docker.io/library/debian:bookworm`) sobre Dgraph real con ACL en `tests/hsp195_apt_dgraph_it.rs` (`hosted`, `proxy` directo con caché offline tras cerrar el upstream, `group` compuesto con firma OpenPGP de Hodei y `by-hash`, y rechazo fail-closed ante `.deb` o `InRelease`/`Release` manipulados) y en `tests/hsp122_apt_e2e.rs` / `tests/hsp122_apt_client.rs`.
- **Límite de acreditación:** los recorridos de `proxy` directo y `group` están acreditados frente a una fixture HTTP local controlada con firmas OpenPGP reales (`MetadataSigner`) y paquetes `.deb` construidos con `dpkg-deb`; no declara acreditación contra un mirror público real como `deb.debian.org`.
- **Versión de cliente:** `apt` `2.6.2` (`debian:bookworm`, `dpkg 1.21.23`, `gpgv 2.2.40`)
- **Política de upstream:** `proxy.allowed_hosts` + `settings.upstream`; APT sirve `hosted`, `proxy` y `group`. En `proxy`, configura `settings.apt.trusted_key_asc` (clave pública del upstream anclada por el operador) y opcionalmente `distributions`, `components` y `architectures`; el proxy aplica verificación OpenPGP y protección anti-rollback/freeze (ver [`mirror-metadata.md`](../security/mirror-metadata.md)) y rechaza escrituras cliente (`PUT` responde `405`). En `group`, `settings.group.members` compone miembros `proxy` y `hosted` bajo la firma OpenPGP propia de Hodei con `Acquire-By-Hash: yes` y snapshots duraderos en Dgraph (también solo lectura: `PUT` responde `405`).
- **Rutas reales:**
  - `hosted`: `PUT /apt/{repo}/pool/.../*.deb`, `GET /apt/{repo}/dists/{suite}/binary-{arch}/Packages`, `GET /apt/{repo}/dists/{suite}/Release`, `GET /apt/{repo}/dists/{suite}/Release.gpg`, `GET /apt/{repo}/key.asc`
  - `proxy`: `GET /apt/{repo}/dists/{dist}/InRelease`, `GET /apt/{repo}/dists/{dist}/Release`, `GET /apt/{repo}/dists/{dist}/Release.gpg`, `GET /apt/{repo}/dists/{dist}/{component}/binary-{arch}/Packages[.gz|.xz]`, `GET /apt/{repo}/dists/{dist}/{component}/binary-{arch}/by-hash/SHA256/{hash}`, `GET /apt/{repo}/pool/.../*.deb` (no expone `/key.asc`: el cliente fija la clave pública del upstream en `signed-by`)
  - `group`: `GET /apt/{repo}/key.asc`, `GET /apt/{repo}/dists/{dist}/InRelease`, `GET /apt/{repo}/dists/{dist}/Release`, `GET /apt/{repo}/dists/{dist}/Release.gpg`, `GET /apt/{repo}/dists/{dist}/main/binary-{arch}/Packages`, `GET /apt/{repo}/dists/{dist}/main/binary-{arch}/by-hash/SHA256/{hash}`, `GET /apt/{repo}/pool/.../*.deb`
  - Límite de carga: `max_body_size` + `256 KiB` (publicación `hosted`)
- **Integridad y caché:** el proxy verifica la firma de `InRelease`/`Release.gpg` contra `trusted_key_asc` y los SHA-256/tamaños de `Packages` y `.deb` antes de servir o publicar en catálogo; si el upstream altera metadatos o un `.deb`, el servicio falla cerrado (`502`) sin catalogar contenido manipulado. Con el upstream no disponible, las entradas ya cacheadas y verificadas siguen sirviéndose desde la caché del proxy.
- **Credenciales seguras y firma:** instala la clave pública de `/apt/{repo}/key.asc` en `/etc/apt/keyrings/` (`signed-by=...`); **nunca** uses `[trusted=yes]` en producción. Usa `/etc/apt/auth.conf.d/` (permisos `600`) para credenciales.

**Ejemplo offline (laboratorio local `127.0.0.1`):**

```bash
# Repositorio APT hosted y clave pública de Hodei (para hosted o group)
curl -sS -X POST "http://127.0.0.1:${PORT}/api/v1/catalog/repositories" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{"name":"doc-apt","format":"apt","mode":"hosted"}'

curl -sS -H "Authorization: Bearer ${HODEI_TOKEN}" \
  "http://127.0.0.1:${PORT}/apt/doc-apt/key.asc" -o hodei-apt.asc

# Conexión de cliente apt-get con signed-by (proxy directo: fija la clave del upstream;
# group/hosted: fija hodei-apt.asc dearmored en /etc/apt/keyrings/)
# deb [signed-by=/etc/apt/keyrings/hodei-apt.gpg] http://127.0.0.1:${PORT}/apt/doc-apt-group bookworm main
```

---

### RPM / Yum (`rpm`)

- **Estado:** `VERIFIED` con el cliente DNF5 real de un contenedor Fedora: en `hosted` por `hsp122_yum_client`, en `proxy` por `hsp235_rpm_proxy` (instalación, reinstalación offline desde el snapshot comprometido y rechazos con el cliente real) y en `group` por `hsp236_rpm_group`; la celda proxy se declara `native_client` en la matriz porque declara el caso del DNF real por el proxy directo junto al caso de protocolo del snapshot, contado cada uno por su cliente (HSP-593; ver [matriz de capacidades](../../crates/hodei-catalog/src/conformance.rs)).
- **Versión de cliente:** DNF5 de la imagen `quay.io/fedora/fedora` (la suite graba la versión que corre); sin versión mínima garantizada más allá de la acreditada.
- **Garantías de firma (REV-05, cada una con su estado):**
  1. **Firma de los metadatos (`repomd.xml.asc`):** acreditada. El cliente real la verifica con `repo_gpgcheck=1` contra la clave que el propio repositorio sirve (`/key.asc`); en `proxy`, además, el servidor verifica la firma del upstream contra la clave fijada en `gpg_key_armor` antes de comprometer el snapshot.
  2. **Checksum del RPM:** acreditado. El proxy solo sirve lo declarado por el `repomd` comprometido y el contenido que no cumple el checksum que anuncia el `primary` no se sirve (fail closed, con cliente real).
  3. **Firma individual del RPM: NO es una garantía de Hodei.** El servidor ni firma ni verifica paquetes individuales: la verificación por paquete es cosa del cliente y su política (`gpgcheck`). Cuando la política del cliente la exige (`gpgcheck=1`), el DNF5 real rechaza un RPM sin firma y un RPM firmado por una clave no autorizada — los casos negativos de `hsp235_rpm_proxy` lo miden con un paquete firmado por una clave que el cliente no importa. No prometas verificación de firma individual como comportamiento del servidor: lo que Hodei garantiza es servir los bytes fieles (checksum) para que esa comprobación del cliente signifique algo.
- **Política de upstream:** `proxy.allowed_hosts` + `settings.upstream`; RPM publica `hosted`, `proxy` y `group`. El proxy requiere `gpg_key_armor` con la clave pública del upstream para verificar y servir la firma de `repomd.xml`.
- **Rutas reales:**
  - `hosted`: `PUT /yum/{repo}/pool/{pkg}.rpm`, `GET /yum/{repo}/repodata/repomd.xml`, `GET /yum/{repo}/repodata/repomd.xml.asc`, `GET /yum/{repo}/key.asc`
  - `proxy`: `GET /yum/{repo}/repodata/repomd.xml`, `GET /yum/{repo}/repodata/repomd.xml.asc`, `GET /yum/{repo}/key.asc`; metadata y paquetes solo desde las rutas declaradas y tras verificar sus checksums.
  - Límite de carga: `max_body_size` + `256 KiB` (publicación hosted).
- **Integridad y caché:** el servicio verifica la firma upstream y los checksums de metadata y paquetes antes de publicar el snapshot; offline solo sirve bytes ya almacenados, sin fallback directo.
- **Credenciales seguras y firma:** configura `gpgcheck=1` y `repo_gpgcheck=1` con `gpgkey=https://artifacts.example.com/yum/doc-rpm/key.asc`; **nunca** uses `gpgcheck=0` ni `sslverify=0` en producción.
- **Acreditación con el cliente real:** la suite `hsp235_rpm_proxy` acredita los metadatos con `repo_gpgcheck=1` y ejercita la firma por paquete con `gpgcheck=1` contra la clave que el repositorio sirve (ver garantías más arriba); las suites de hosted (`hsp122`) y group (`hsp236`) acreditan solo los metadatos, sin ejercitar la firma individual.

**Ejemplo offline de repositorio hosted (laboratorio local `127.0.0.1`):**

```bash
curl -sS -X POST "http://127.0.0.1:${PORT}/api/v1/catalog/repositories" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{"name":"doc-rpm","format":"rpm","mode":"hosted"}'

curl -sS -H "Authorization: Bearer ${HODEI_TOKEN}" \
  "http://127.0.0.1:${PORT}/yum/doc-rpm/key.asc" -o hodei-rpm.asc
```

---

### Helm clásico (`helm`)

- **Estado:** `VERIFIED` con cliente `helm` v4 real en `hosted` por `hsp364_helm_client`, en `proxy` por `hsp365_helm_proxy` y en `group` por `hsp374_helm_group`, con upstream local controlado y Dgraph real; las pruebas adicionales de TTL y revocación del proxy pasaron en el destino integrado, pero la aceptación de HSP-365 sigue pendiente.
- **Versión de cliente:** `helm` `v4.x` (`repo add` / `repo update` / `pull` / `template` / `pull --verify`)
- **Superficie real:** `/helm/{repo}/index.yaml`, `/helm/{repo}/charts/{chart}-{version}.tgz` y su `.prov`
- **Hosted:** la publicación usa la API de Hodei (`PUT /helm/{repo}/charts/{chart}-{version}.tgz` y opcionalmente `.tgz.prov`; no existe `helm push` clásico). El `Chart.yaml` debe coincidir con el nombre y la versión del archivo, el `.prov` debe declarar el `sha256` del chart publicado y una versión publicada es inmutable (`409`). El `index.yaml` se deriva en cada lectura del catálogo + CAS.
- **Proxy:** espejo del `index.yaml` y charts de un upstream clásico (`mode: "proxy"` con `config_settings.proxy.upstream` y `proxy.cache`). Valida cada URL del índice y cada redirección contra la allowlist de egress y política SSRF (`HODEI_PROXY__ALLOWED_HOSTS`), reescribe las URLs a rutas relativas al proxy para que el cliente descargue siempre desde Hodei, conserva bytes y `.prov` íntegros (verificando el `sha256` contra el índice antes de confirmar en CAS), aplica el canal `trusted` sobre los digests, rechaza la publicación (`403`/`405`) y sirve caché verificada en modo offline sin exponer contenido revocado ni desconocido.
- **Group:** el grupo no almacena nada: es una lista ordenada de repositorios de charts (hosted y proxy) y su `index.yaml` es la composición de lo que ofrecen sus miembros. Cada versión de chart pertenece a **un** miembro —el primero en precedencia que la ofrece— y la URL que descarga el cliente nombra el chart, su versión y los bytes anunciados, sin nombrar al miembro (un repositorio que el llamador no puede leer no se anuncia). Dos miembros que ofrecen la misma versión con **bytes distintos** son un conflicto explícito (`409`); un nombre de chart que un repositorio **hosted** de la cuenta ya tiene no se resuelve jamás desde un upstream (ni siquiera cuando quien lo tiene no se puede leer: la omisión de un miembro nunca es un salto a un upstream público); la reserva de namespaces del grupo (`namespaces.reserved`) gobierna los nombres de chart igual; un miembro que falla detiene la composición; la `.prov` se sirve junto al chart que firma, desde el mismo miembro; y el grupo **nunca publica** (`405` a quien está autorizado, `403` a quien no lo está).
- **Credenciales seguras:** `helm repo add hodei https://artifacts.example.com/helm/{repo}/ --username <usuario> --password <token>` (en producción siempre HTTPS; el token viaja como password Basic y se evalúa por Cedar `UploadAsset`/`DownloadAsset`).

**Ejemplo offline (laboratorio local `127.0.0.1`):**

```bash
# Crear el repositorio helm clásico hosted
curl -sS -X POST "http://127.0.0.1:${PORT}/api/v1/catalog/repositories" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{"name":"doc-helm","format":"helm","mode":"hosted"}'

# Crear un repositorio helm clásico proxy (requiere proxy.allowed_hosts)
curl -sS -X POST "http://127.0.0.1:${PORT}/api/v1/catalog/repositories" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{"name":"doc-helm-proxy","format":"helm","mode":"proxy","config_settings":{"proxy":{"upstream":{"id":"charts-up","url":"https://charts.example.com/","scopes":["/"]},"cache":{"ttl":{"metadata_secs":300},"stale_if_error_secs":3600}}}}'

# Publicar el chart y su procedencia por la API de publicación de Hodei (solo hosted)
curl -sS -X PUT --data-binary @demo-0.1.0.tgz \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: application/octet-stream" \
  "http://127.0.0.1:${PORT}/helm/doc-helm/charts/demo-0.1.0.tgz"
curl -sS -X PUT --data-binary @demo-0.1.0.tgz.prov \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: text/plain" \
  "http://127.0.0.1:${PORT}/helm/doc-helm/charts/demo-0.1.0.tgz.prov"

# Consumir con el cliente clásico real (hosted o proxy)
helm repo add hodei "http://127.0.0.1:${PORT}/helm/doc-helm-proxy/" --username user --password "${HODEI_TOKEN}"
helm repo update
helm pull hodei/demo --version 0.1.0 --verify --keyring pubring.gpg
helm template hodei/demo --version 0.1.0
```

Los charts Helm sobre OCI (`helm push`/`helm pull` con `oci://`) siguen por la superficie `oci` en `/v2/{repo}/...` y son un dialecto distinto, anunciado aparte.

---

### Hugging Face (`hf`)

- **Estado:** `VERIFIED` con cliente `hf` real (`huggingface_hub` 1.2.3) en `hosted` por `hsp369_hf_hosted_client` y en `proxy` por `hsp368_hf_proxy`, con Dgraph real y el cliente real en las dos direcciones
- **Versión de cliente:** `hf` 1.2.3 (`upload`, `download`, `download --revision <commit>`)
- **Política de upstream:** `hosted` no sale a la red: publica contra la propia API; `proxy` usa `proxy.allowed_hosts` + `settings.upstream` (ver [`hf-proxy.md`](hf-proxy.md))
- **Rutas reales:**
  - `hosted`: `/hf/{repo}/api/repos/create`, `/hf/{repo}/api/models/{owner}/{name}/preupload/{rev}`, `/hf/{repo}/{owner}/{name}.git/info/lfs/objects/batch`, `/hf/{repo}/lfs/put/{owner}/{name}/{oid}/{size}`, `/hf/{repo}/lfs/verify/{owner}/{name}/{oid}`, `/hf/{repo}/api/models/{owner}/{name}/commit/{rev}` y `/hf/{repo}/api/models/{owner}/{name}/branch/{branch}`; en lectura, `/hf/{repo}/api/models/{owner}/{name}/revision/{rev}`, `/hf/{repo}/api/models/{owner}/{name}/tree/{rev}`, `/hf/{repo}/{owner}/{name}/resolve/{rev}/{fichero}` y `/hf/{repo}/cdn-lfs/{owner}/{name}/{commit}/{sha256}/{fichero}`
  - `proxy`: las mismas de lectura, resueltas contra el upstream declarado
- **Credenciales seguras:** `HF_TOKEN` con el token del catálogo (`Bearer`), y una clave de firma en `[signing]` porque la URL de subida **es** la credencial (ver [`configuration.md`](configuration.md) §5.9)

**Ejemplo offline (laboratorio local `127.0.0.1`):**

```bash
# Crear el repositorio hf hosted
curl -sS -X POST "http://127.0.0.1:${PORT}/api/v1/catalog/repositories" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{"name":"doc-hf","format":"hf","mode":"hosted"}'

# El documento de la revisión publicada (su "sha" es el commit de 40 hex)
curl -sS -H "Authorization: Bearer ${HODEI_TOKEN}" \
  "http://127.0.0.1:${PORT}/hf/doc-hf/api/models/hodei/demo-model/revision/main"
```

**Ejemplo con cliente nativo:**

```bash
# Publicar y resolver con el cliente hf real
export HF_ENDPOINT="http://127.0.0.1:${PORT}/hf/doc-hf"
export HF_TOKEN="${HODEI_TOKEN}"
hf upload hodei/demo-model ./demo-model --commit-message "primera version"
hf download hodei/demo-model --revision <commitOid>
```

El detalle de la ingesta —el contrato medido, la visibilidad de la revisión,
los límites declarados y la evidencia— está en
[`hf-hosted.md`](hf-hosted.md).

---

### Helm-OCI (`oci` + `helm`)

- **Estado:** `VERIFIED` con el cliente `helm` real: la suite `tests/hsp121_helm_oci.rs` publica un chart en la superficie OCI del hub y lo vuelve a bajar byte a byte (3/3, con el sha256 del `.tgz` comprobando que el chart que vuelve es el que se marchó; la suite siembra el repositorio de formato `helm`, no `oci`, y el hub sirve los dos formatos sobre `/v2/`). La suite está en la etapa de integración de la CI local y, desde HSP-452, resuelve ella misma el cliente: `HELM_OCI_BIN`, luego `HELM_BIN`, y por último el `helm` del PATH.
- **Versión de cliente:** `helm` `3.14+` (soporte OCI nativo). La CI la ejercita con la 3.19 porque el registro del laboratorio es HTTP plano: exporta `HELM_OCI_BIN` con el cliente 3.19 del laboratorio, y `helm registry login --plain-http` no existe antes de la 3.18 (las 3.15, 3.16 y 3.17 lo rechazan con `unknown flag: --plain-http`). La variable es propia de esta superficie porque `HELM_BIN` la leen las tres suites de Helm clásico (`hsp364`, `hsp365` y `hsp374`), que exigen la versión 4.x. Sin `HELM_OCI_BIN` y sin `HELM_BIN`, la suite cae en el `helm` del PATH, que es la v4, y el push falla con `invalid reference: missing registry or repository`.
- **Layout del hub y cliente que lo publica:** el cliente que lo publica es el `helm` 3.19, dentro del rango que declara esta superficie (`3.14+`). Las peticiones que hace el cliente están medidas en la 3.19 y anotadas en `evidence/hsp452-validacion.txt`:
  - La 3.19 publica con la referencia del solo registro (`oci://{host}`) en un solo nivel: `POST /v2/{repo}/blobs/uploads/` y `PUT /v2/{repo}/manifests/sha256:...`. En la 3.19 el nombre del chart es el del repositorio OCI, así que ese `{repo}` es el nombre del chart y el chart aterriza en el repositorio del hub que se llama como él.
  - La v4 (el cliente de la superficie clásica, documentada como `v4.x`) **no lo publica** en el layout del hub: exige que la referencia traiga repositorio —con la del solo registro ni siquiera parsea: `invalid reference: missing registry or repository`— y añade siempre el nombre del chart al final de la ruta, de modo que escribe `POST /v2/{repo}/{chart}/blobs/uploads/` y `PUT /v2/{repo}/{chart}/manifests/sha256:...`, un nivel más abajo. El nombre que resuelve el hub es `{repo}/{chart}`, no `{repo}`: los bytes no aterrizan en el repositorio que nombra la referencia.
  - El pull es idéntico en los dos clientes: `GET /v2/{repo}/manifests/{version}`.
  - **El push y el pull no van al mismo sitio:** en la 3.19, un push con referencia CON repositorio escribe en `/v2/{repo}/{chart}/...`, mientras que el pull de esa misma referencia lee en `/v2/{repo}/manifests/{version}`. La combinación que funciona es la que usa la suite: push con `oci://{host}` y pull con `oci://{host}/{chart}`.
- **Política de upstream:** `proxy.allowed_hosts` + `settings.upstream` (nota: `helm` no tiene superficie HTTP propia en `serves_modes()`; los charts se publican y descargan sobre la superficie `oci` en `/v2/{repo}/...`)
- **Rutas reales:**
  - `hosted`: `/v2/{repo}/manifests/{tag}` y `/v2/{repo}/blobs/{digest}` (mismo repositorio `format: "oci", mode: "hosted"`)
  - `group`: `/v2/{repo}/...`
- **Credenciales seguras:** `helm registry login artifacts.example.com` (sobre HTTPS en producción; verifica provenance/digests y no uses `--insecure` en producción).

**Ejemplo offline (laboratorio local `127.0.0.1`):**

```bash
# Los charts Helm usan un repositorio de formato "oci"
curl -sS -X POST "http://127.0.0.1:${PORT}/api/v1/catalog/repositories" \
  -H "Authorization: Bearer ${HODEI_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{"name":"doc-helm-oci","format":"oci","mode":"hosted"}'

# Verificar disponibilidad de la superficie /v2/
curl -sS -H "Authorization: Bearer ${HODEI_TOKEN}" \
  "http://127.0.0.1:${PORT}/v2/"
```

---

## 3. Operaciones: copia de seguridad, restauración y actualización

- **Copia de seguridad y restauración**: en el perfil de grafo la copia es la de Dgraph y la del bucket S3; la herramienta `hodei-recovery` se retiró en HSP-314 F4 (su registro histórico está en la sección **RECOVERY** de [`uat/UAT-OPERATIONS.md`](../../uat/UAT-OPERATIONS.md#recovery--copia-restauración-scrub-y-reparación)).
- **Actualización (upgrade) de versión**:
  1. Detén el servicio (`hodei-artifacts-api`); la copia es la de Dgraph y la del bucket S3.
  2. Haz la copia de Dgraph y del bucket S3.
  3. Despliega el nuevo paquete `tar.gz` generado por [`scripts/package-release.sh`](../../scripts/package-release.sh) verificando su `.sha256`.
  4. Arranca el servicio y valida `/health/ready` y `GET /api/v1/capabilities`.
