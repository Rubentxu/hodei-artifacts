# Hodei Artifacts

> **Parte de la plataforma de seguridad [Hodei](https://github.com/hodei-security-platform)** · [English version](README.md)

**hodei-artifacts** es el registro de artefactos nativo en Rust de **Hodei**: alojamiento multiformato de paquetes, almacén direccionado por contenido, autorización Cedar ABAC y auditoría de seguridad en un único binario independiente.

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![Rust Edition: 2024](https://img.shields.io/badge/Rust-Edition%202024-orange)](https://www.rust-lang.org/)

> **Estado actual:** lo que está implementado, verificado y excluido se detalla en **[ARCHITECTURE_STATUS.md](ARCHITECTURE_STATUS.md)**.

![Demo animada: hodei-artifacts arranca, publica y descarga un blob Raw y un paquete Maven, y verifica los digests](docs/community/quickstart-demo.gif)

*Grabación real de `scripts/community-quickstart.sh run` (los digests y puertos varían en cada ejecución). Se regenera con [`scripts/render-demo.sh`](scripts/render-demo.sh); grabación de origen: [`quickstart-demo.cast`](docs/community/quickstart-demo.cast).*

---

## Perfil productivo: Dgraph + S3 (HSP-314 F2)

El build por defecto y el archivo/imagen OCI de release son el **perfil de grafo**: un Alpha de Dgraph es la autoridad única de los metadatos y los bytes viven en S3 (`RUN_MODE=dgraph`, `config/dgraph.toml`). El motor embebido (SurrealDB/RocksDB) y la feature `legacy` se retiraron en HSP-314 F4: el grafo es el único perfil y un despliegue sin `[graph]` se rechaza con `GRAPH_PROFILE_REQUIRED`. Despliega con [`compose.external.yaml`](compose.external.yaml) (Dgraph + Garage + API), [`compose.yaml`](compose.yaml) (solo la API, con tu Dgraph y tu S3) o el [chart de Helm](charts/hodei-artifacts/README.md); véase [`docs/community/operations.md`](docs/community/operations.md). La investigación, los hechos de riesgo y el reactor de CVE no están cableados en este perfil todavía (HSP-314 F3) y siguen cerrados.

## Quickstart en 60 segundos (sin compilar Rust)

> **Laboratorio sobre el perfil de grafo.** El laboratorio de abajo ejecuta el binario de release en el perfil de grafo: el script levanta con Podman un Dgraph (Zero + Alpha con ACL) y un LocalStack S3 desechables (`hodei-community-*`, se retiran al terminar), o usa los tuyos con `--graph-endpoint`, `--s3-endpoint` y `--s3-bucket`. Sin Podman y sin endpoints termina con el código 77 (`NOT_RUN`) en lugar de fingir que corrió.

Levanta un laboratorio local aislado desde el paquete de release: arranca el servidor, acuña un JWT efímero, crea repositorios `raw` + `maven2`, publica y descarga paquetes y verifica sus digests:

```bash
# VERSION and TARGET select the archive: véase "De dónde sale el archivo" más abajo.
VERSION=0.2.0
TARGET=x86_64-unknown-linux-gnu
PKG="hodei-artifacts-api-$VERSION-$TARGET"

# Verifica el digest del archivo, descomprímelo y ejecútalo.
sha256sum -c --ignore-missing "${SUMS:-$PKG.tar.gz.sha256}"
tar -xzf "$PKG.tar.gz" && cd "$PKG"
./community-quickstart.sh run
```

**De dónde sale el archivo.** `VERSION` y `TARGET` son los dos marcadores que resuelve el bloque (`TARGET` es `rustc -vV | sed -n 's/^host: //p'` en la máquina que lo construyó). Las releases se publican en <https://github.com/Rubentxu/hodei-artifacts/releases> como `hodei-artifacts-api-<version>-<target>.tar.gz` más un fichero `SHA256SUMS`; para una release define `SUMS=SHA256SUMS` antes del bloque (mismo formato `sha256sum` que el `.tar.gz.sha256` que [`scripts/package-release.sh`](scripts/package-release.sh) escribe junto al archivo). La última release publicada (`v0.2.0`) es anterior al quickstart comunitario y **no** incluye `community-quickstart.sh`: hasta que se publique una más nueva, construye el archivo desde un checkout con `scripts/package-release.sh` (escribe `dist/hodei-artifacts-api-<version>-<target>.tar.gz` y su `.sha256`) y ejecuta el bloque desde `dist/`. [`tests/hsp241_community_quickstart.rs`](tests/hsp241_community_quickstart.rs) extrae este mismo bloque y lo ejecuta contra el archivo que produce ese script, sin `cargo` en el `PATH`.


- **Guía completa de Quickstart:** [`docs/community/quickstart.md`](docs/community/quickstart.md) (o desde un checkout del repositorio: `scripts/community-quickstart.sh run --archive dist/hodei-artifacts-api-<version>-<target>.tar.gz`)
- **Guías de usuario por ecosistema:** [`docs/community/ecosystems.md`](docs/community/ecosystems.md) — [Maven 2](docs/community/ecosystems.md#maven-2-maven2) · [npm](docs/community/ecosystems.md#npm-npm) · [PyPI](docs/community/ecosystems.md#pypi-pypi) · [OCI](docs/community/ecosystems.md#oci-oci) · [Cargo](docs/community/ecosystems.md#cargo-cargo) · [APM](docs/community/ecosystems.md#apm-registry-apm) · [NuGet](docs/community/ecosystems.md#nuget-nuget) · [Go](docs/community/ecosystems.md#go-go) · [APT](docs/community/ecosystems.md#apt-apt) · [RPM / Yum](docs/community/ecosystems.md#rpm--yum-rpm) · [Helm-OCI](docs/community/ecosystems.md#helm-oci-oci--helm)

---

## La consola web

La consola es la interfaz del servicio: la API la sirve desde su propio origen, en la raíz (`/`), y las rutas de la API conservan sus propias respuestas. Es una compilación de ficheros estáticos que el servicio lee de un directorio que se le indica; la dirección que llama el navegador es configuración de ejecución (`[console] api_base_url`), de modo que la misma compilación sirve a cualquier despliegue.

Dónde está la consola en cada forma de despliegue:

| Despliegue | La consola | Cómo la encuentra el servicio |
| --- | --- | --- |
| Chart de Helm | La imagen la lleva en `/app/web` | El chart declara `HODEI_CONSOLE__ROOT` (`console.root`, activo por defecto) |
| Imagen OCI | La imagen la lleva en `/app/web` | Declara `HODEI_CONSOLE__ROOT=/app/web` |
| [`scripts/install.sh`](scripts/install.sh) | El archivo la lleva en `web/`; el instalador la copia a `../share/hodei-artifacts/console`, junto a los binarios | El instalador escribe `[console] root` en la configuración que inicializa; una configuración propia necesita `export HODEI_CONSOLE__ROOT="<ese directorio>"` |
| Un checkout | `scripts/build-console.sh web` | `HODEI_CONSOLE__ROOT="$PWD/web"` |

La consola pregunta al servicio qué puede hacer el principal: nunca inventa un rol, y el servicio sigue siendo la autoridad. Un despliegue que declara una raíz de consola cuyo directorio no existe se niega a arrancar, porque un despliegue que pide la consola y no la recibe es peor que uno que dice que no la tiene.

---

## Por qué hodei-artifacts

- **Seguridad *fail-closed* por defecto:** la superficie administrativa (`/api/v1` IAM, políticas, esquemas, playground) está cerrada por defecto (`admin_api_enabled = false`); las rutas de negocio exigen JWT Bearer verificado y políticas Cedar ABAC por repositorio.
- **Direccionado por contenido y auditable:** hub de blobs deduplicado por SHA-256 (`hodei-hub` con CAS local o backend compatible con S3), registro de auditoría de seguridad y `scrub` por HTTP.
- **10 ecosistemas de paquetes en un solo binario:** superficies de protocolo nativas para `raw`, `oci`, `maven2`, `npm`, `pypi`, `cargo`, `go`, `nuget`, `apt` y `rpm` (además de charts Helm sobre OCI), sin JVM ni pausas de GC.
- **Gobierno estricto de dirección pública:** `public_base_url` y `trusted_proxies` se controlan exclusivamente por configuración, nunca por cabeceras `Host` o `X-Forwarded-*` no confiables.

> **Regla de producción (TLS y firmas):** el servicio no termina TLS: en producción ponlo siempre detrás de un proxy inverso que termine TLS y declara la URL pública (`public_base_url = "https://..."`; ver [`docs/community/configuration.md`](docs/community/configuration.md)) y mantén activa la verificación de firmas e integridad (GPG en APT/RPM, digests/firmas en OCI y Helm-OCI, `integrity` SRI en npm, SHA-1/SHA-256 en Maven y PyPI). Los ejemplos con `http://127.0.0.1` están acotados exclusivamente a desarrollo y laboratorio offline.

---

## Matriz de capacidades (`GET /api/v1/capabilities`)

Derivada de [`RepositoryFormat::served()`](crates/hodei-catalog/src/model.rs), [`RepositoryFormat::serves_modes()`](crates/hodei-catalog/src/model.rs) y [`conformance.rs`](crates/hodei-catalog/src/conformance.rs):

| Formato | `hosted` | `proxy` | `group` | Prefijo de ruta HTTP |
| --- | --- | --- | --- | --- |
| `raw` | Sí | Sí | Sí | `/repository/{repo}/...` |
| `oci` | Sí | Sí | Sí | `/v2/{repo}/...` |
| `maven2` | Sí | Sí | Sí | `/repository/{repo}/...` |
| `npm` | Sí | Sí | Sí | `/npm/{repo}/...` |
| `pypi` | Sí | Sí | Sí | `/pypi/{repo}/...` |
| `cargo` | Sí | Sí | Sí | `/cargo/{repo}/...` |
| `go` | Sí | Sí | Sí | `/go/{repo}/...` |
| `nuget` | Sí | Sí | Sí | `/nuget/{repo}/...` |
| `apt` | Sí | Sí | Sí | `/apt/{repo}/...` |
| `rpm` | Sí | Sí | Sí | `/yum/{repo}/...` |
| `terraform` | Sí | Sí | No | `/terraform/{repo}/...` |
| `conan` | Sí | Sí | Sí | `/conan/{repo}/...` |
| `galaxy` | Sí | Sí | Sí | `/galaxy/{repo}/...` API v3 de collections; el grupo compone sus miembros y cada versión de collection pertenece al miembro que la declara (ver [`docs/community/galaxy-group.md`](docs/community/galaxy-group.md)) |
| `apm` | Sí | Sí | Sí | `/apm/{repo}/...` |
| `helm` | Sí | Sí | Sí | `/helm/{repo}/...` `index.yaml` clásico (hosted derivado por `PUT /helm/{repo}/...` y proxy espejo con verificación de egress/digest/.prov y caché offline; el grupo compone ambos en un solo índice y cada versión de chart pertenece a un miembro, y nunca publica; sin `helm push` clásico); Helm OCI sigue sobre `oci` (`/v2/`) |
| `hf` | Sí | Sí | No | `/hf/{repo}/...` dialecto del hub: la modalidad hosted ingiere modelos con el cliente `hf` real (`hf upload` publica, `hf download --revision <commit>` resuelve los mismos bytes) y el contenido sembrado de solo lectura lo sigue sirviendo el mismo dialecto; el proxy de modelos resuelve una revisión contra el hub upstream y fija el commit al que resuelve (ver [`docs/community/hf-hosted.md`](docs/community/hf-hosted.md)) |

APM Registry HTTP API v1 es un dialecto experimental, servido en modalidad hosted y proxy. Sus paquetes ZIP inmutables usan el CAS existente y se validan sin ejecutar su contenido; el proxy resuelve el documento de versiones y el archivo contra el upstream declarado y conserva el digest y el origen de lo que descarga. El [subregistro de descriptores MCP](docs/community/mcp-registry.md) ofrece descubrimiento protocol-only de `server.json` (MCP Registry v0.1); no ejecuta servidores ni afirma autenticación de publishers oficiales, y su perfil de publicación es cerrado: el descriptor se compone de valores controlados y ranuras de referencia, y lo demás se rechaza antes de escribir nada.

---

## Seguridad y operaciones

- **Referencia de configuración:** [`docs/community/configuration.md`](docs/community/configuration.md) · **Operación:** [`docs/community/operations.md`](docs/community/operations.md) · **Plantilla de notas de release:** [`docs/community/release-notes-template.md`](docs/community/release-notes-template.md)
- **Superficie administrativa:** [`docs/security/admin-surface.md`](docs/security/admin-surface.md) y [`docs/security/production-auth.md`](docs/security/production-auth.md)
- **Acceso a repositorios y eventos de auditoría:** [`docs/security/repository-read.md`](docs/security/repository-read.md) y [`docs/security/audit-events.md`](docs/security/audit-events.md)
- **Copia de seguridad y restauración:** copias de Dgraph y del bucket S3; la herramienta `hodei-recovery` se retiró en HSP-314 F4 (historia en [`uat/UAT-OPERATIONS.md`](uat/UAT-OPERATIONS.md#recovery--copia-restauración-scrub-y-reparación))
- **Actualización y empaquetado de release:** [`scripts/package-release.sh`](scripts/package-release.sh) y [`docs/community/ecosystems.md`](docs/community/ecosystems.md#3-operaciones-copia-de-seguridad-restauración-y-actualización)
- **Visión general de arquitectura y seguridad:** [`docs/architecture.md`](docs/architecture.md), [`docs/security.md`](docs/security.md)

---

## Desarrollo y contribución

```bash
# Compilar todo el workspace
cargo build --workspace

# Ejecutar pruebas afectadas (puerta del día a día)
./scripts/test-affected.sh

# Arrancar el servidor API desde código fuente
cargo run --bin hodei-artifacts-api
```

- **CI local:** [`pipeline.kts`](pipeline.kts) (PipelineK) y [`docs/ci-strategy.md`](docs/ci-strategy.md)
- **Organización de tests (superado, histórico):** [`docs/testing-organization.md`](docs/testing-organization.md)
- **Contratos UAT:** [`uat/README.md`](uat/README.md), [`uat/UAT-FORMATS.md`](uat/UAT-FORMATS.md)

### Arquitectura del workspace

El workspace activo en [`Cargo.toml`](Cargo.toml) contiene 24 miembros (23 crates en `crates/` más el crate raíz `.`). Los crates de la generación anterior que estaban excluidos se eliminaron (ver [ARCHITECTURE_STATUS.md](ARCHITECTURE_STATUS.md)).

- `.` — `hodei-artifacts-api` (API HTTP Axum, router, handlers, bootstrap)
- `crates/kernel` — Núcleo compartido: HRN v2, dominio, puertos
- `crates/hodei-iam` — Identity & Access Management
- `crates/hodei-policies` — Motor Cedar: schema, validación, evaluación
- `crates/hodei-evidence` — Dominio y verificación de evidencia
- `crates/hodei-evidence-storage` — Almacenamiento Dgraph para evidencia
- `crates/hodei-trust-policy` — Políticas de confianza y puertas de promoción
- `crates/hodei-trust-policy-storage` — Almacenamiento Dgraph para políticas de confianza
- `crates/hodei-risk` — Hechos y evaluación de riesgo
- `crates/hodei-risk-storage` — Almacenamiento Dgraph para riesgo
- `crates/hodei-reachability` — Análisis de alcanzabilidad y linaje
- `crates/hodei-reactive` — Coordinación reactiva de eventos y ciclo de vida
- `crates/hodei-hub` — Hub de blobs direccionado por contenido e integridad
- `crates/hodei-hub-s3` — Adaptador de almacén compatible con S3
- `crates/hodei-catalog` — Catálogo de repositorios, matriz de conformidad y reglas proxy/group
- `crates/hodei-catalog-storage` — Almacenamiento Dgraph para el catálogo
- `crates/hodei-audit` — Registro de eventos de auditoría de seguridad
- `crates/hodei-investigator` — Motor de investigación de cadena de suministro
- `crates/hodei-investigator-storage` — Almacenamiento Dgraph para investigaciones
- `crates/hodei-simulation` — Simulación de políticas y grafo
- `crates/hodei-simulation-storage` — Almacenamiento Dgraph para simulaciones
- `crates/hodei-counterfactual` — Evaluación contrafactual de políticas
- `crates/hodei-spike-ladybug` — Spike de almacenamiento en grafo
- `crates/hodei-graph-client` — Cliente de consultas de grafo

## Licencia

MIT — ver [LICENSE](LICENSE).
