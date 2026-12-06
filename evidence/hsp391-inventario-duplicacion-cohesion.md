# HSP-391 — Inventario de duplicación y cohesión del adaptador de catálogo

> Evidencia del PRIMER paso de HSP-391 ([REV-06]). **NO es la entrega.**
> Base: `0f541a2` (origin/main, rama `feat/hsp-391-rev06-catalog-cohesion`). Fecha: 2026-12-06.
> Alcance examinado: `crates/hodei-catalog-storage/src/dgraph.rs` (7.739 líneas), sus submódulos
> `dgraph/` (`gc_ledger.rs`, `location_journal.rs`, `package_key_backfill.rs`, `rpm_snapshot_tests.rs`),
> `crates/hodei-catalog/src/ports.rs`, `src/publication.rs`, `src/resolution.rs`,
> `src/handlers/mcp.rs`, `src/handlers/mcp_mirror.rs`, `src/bundles/capsule_dgraph.rs`.
> Todas las referencias fichero:línea se midieron sobre `0f541a2`.

## Zona A — Lectura paginada por claves canónicas (puerto estrenado por HSP-387): DUPLICACIÓN DEMOSTRADA

Los métodos del puerto (`CatalogReader::assets_page` en `dgraph.rs:3357`,
`CatalogReader::assets_of_package` en `dgraph.rs:3486`, y su antecesor directo
`assets_under` en `dgraph.rs:3305`) reconstruyen a mano los mismos invariantes:

| # | Defecto | Sitios (fichero:línea sobre 0f541a2) |
| --- | --- | --- |
| A1 | Cota superior del rango de prefijo (`{prefix}\u{10FFFF}`) reconstruida a mano | `dgraph.rs:3320` (`assets_under`), `:3383` (`assets_page`), `:3505` (`assets_of_package`); el fragmento DQL `ge(asset_path,…) AND le(asset_path,…)` se repite en `:3322-3325`, `:3394-3395` y `:3511` |
| A2 | Mapeo nodo→`AssetRecord` (`AssetRow::from_node` → `asset_path` → `into_record`) idéntico, cuatro líneas | `dgraph.rs:3350-3352`, `:3420-3422`, `:3535-3537` |
| A3 | Chequeo de tope `MAX_ASSETS_UNDER` + error `"… holds more assets than the catalog is willing to list"` | `dgraph.rs:3327-3331` (sujeto "prefix"), `:3515-3519` (sujeto "package") |
| A4 | Comparador de identidad `(package_name, package_version)` escrito dos veces DENTRO de `assets_page` | `dgraph.rs:3425-3435` (`fetched.sort_by`) y `:3463-3473` (`whole.sort_by`), idénticos |
| A5 | El invariante del cursor de identidad existe dos veces, en dos lenguajes: como filtro DQL (`gt(package_name) OR (eq AND gt(package_version))`) y como post-filtro Rust `(name, version) > cursor` tras reparar el grupo frontera | DQL: `dgraph.rs:3386-3392`; Rust: `:3456-3466`. Cambiar el orden de la identidad exige tocar ambos con semántica distinta — el riesgo exacto que el AC#1 nombra |
| A6 | Cohesión: `assets_page` (`:3357-3484`, ~128 líneas) mezcla autorización (`decide`), construcción DQL, mapeo, ordenación, reparación del grupo frontera (con llamada interna a `assets_of_package`, `:3450`), truncado y veredicto de `more` | Una sola responsabilidad estrenada por HSP-387 repartida en un método; es la candidata natural de extracción que el brief ordena |

**Veredicto:** la lectura paginada/indexada por claves canónicas es una responsabilidad
cohesiva con duplicación demostrada (A1-A5). Se extrae a un submódulo de la casa:
`dgraph/paged_reads.rs`.

## Zona B — Composición de claves canónicas: SIN duplicación demostrada

- `asset_key` (`dgraph.rs:500`), `package_key` (`:513`), `version_key` (`:523`),
  `tag_key` (`:539`) son el punto único de composición. Los 15 usos de `package_key`
  dentro del adaptador (p. ej. `:1743`, `:1787`, `:2038`, `:2625`, `:3510`, `:5179`,
  `:5207`, `:5485`) y el submódulo `package_key_backfill` (que la importa con
  `use super::package_key`, `package_key_backfill.rs:15`) pasan por ahí.
- Ningún handler ni caso de uso reconstruye `package_key` ni el filtro de cuenta a mano:
  el grep sobre `src/` y `crates/hodei-catalog/src/` no arroja usos fuera del adaptador.
  Los consumidores del puerto nuevo (`src/handlers/mcp.rs:1709/1758/1831`,
  `src/handlers/mcp_mirror.rs:1216/1288`) lo llaman por el trait y jamás ven tipos de Dgraph.
- `src/bundles/capsule_dgraph.rs:205` define SU PROPIO `asset_key(tenant, image_digest, path)`:
  es otro contexto acotado (cápsulas, clave tenant+digest), no el catálogo. **No es duplicación.**
- El filtro de cuenta `eq(hodei.catalog.asset.account, …)` se repite en cada query del
  adaptador (`:3323`, `:3394`, `:3511`, `:3784`, `:5433`, …): es la forma natural del DQL
  por consulta, no un invariante reconstruido fuera de sitio. No se unifica globalmente;
  solo queda poseído por el módulo de lectura paginada dentro de su alcance.

**Veredicto:** no hay duplicación demostrada que eliminar aquí. La composición canónica
ya vive en un sitio; declararlo es parte del entregable honesto.

## Zona C — Ventana de búsqueda (`asset_window_dql`): NO candidata

`asset_window_dql` (`dgraph.rs:5415`) y su lectora `the_asset_window` (`:5334`) tienen
raíces propias (digest con grant, `package_key`, trigram, walk de repositorio), su propio
cursor (`after_path`) y sus tests unitarios (`:7284`, `:7317`, `:7334`, `:7410`). No
reconstruye el rango de prefijo ni el cursor de identidad de la paginación (A1/A5).
Fusionarla con la lectura paginada no eliminaría ningún defecto demostrado. Fuera de alcance.

## Zona D — Lecturas por `package_key` al servicio de mutaciones: SIN duplicación demostrada

`the_package_versions` (`dgraph.rs:5172`) y `the_other_assets_of_package` (`:5198`)
componen la clave por el punto único (`:5179`, `:5207`) y mapean a `VersionRow`/`uid`,
no a `AssetRecord`. Lo único que comparten con la zona A es el esqueleto de una línea
`q(func: eq(…package_key…))`. Sin defecto demostrado: se quedan donde están.

## Decisión de extracción

**Se extrae (1 responsabilidad):** `dgraph/paged_reads.rs`, la lectura de listado de
activos acotada por prefijo y por identidad canónica — cuerpos de `assets_under`,
`assets_page` y `assets_of_package` como métodos inherentes `the_*` (patrón de la casa,
como `the_asset_window`), con la maquinaria compartida única: cota de prefijo, fragmento
DQL de rango, filtro de identidad DQL, post-filtro de identidad Rust, comparador,
mapeo nodo→registro y chequeo de tope.

**Forma de la conexión:** un solo `impl CatalogReader for DgraphCatalogStore` no puede
dividirse entre módulos (coherencia Rust), así que el trait conserva en `dgraph.rs`
delegaciones finas de una línea hacia los métodos inherentes del submódulo. El patrón
replica a `package_key_backfill`/`gc_ledger` (`use super::{DgraphCatalogStore, …}`).

**Delta declarado (no observable):** hoy `assets_page` autoriza y, al reparar el grupo
frontera (`:3450`), la llamada interna pasa por el método del trait y autoriza OTRA vez
doble veredicto imposible: mismo `AccessRequest::repository(Read)` dos veces. Tras la
extracción la decisión vive como primera línea de cada método inherente, así que el
gate interno sigue ejecutándose dos veces en ese camino — comportamiento idéntico — y
una llamada directa por el trait ejecuta exactamente una. Ningún dato devuelto cambia;
la batería focal y la IT son el oráculo.

**NO se extrae:** ventana de búsqueda (zona C), lecturas para mutaciones (zona D),
composición canónica (zona B, ya en un sitio), y NO se crea crate ni interfaz por
función ni gate de tamaño (AC#2/AC#3).

## Verificación prevista (proporcional, sin gates globales)

Por paso: `cargo test -p hodei-catalog --lib`, `-p hodei-catalog-storage --lib`,
`--test hsp387_mcp_pagination` (4), `hsp380_mcp_mirror` (21), `hsp383_mcp_group` (15),
`hsp372_mcp_registry` (47), fmt, clippy `-D warnings`. Al cierre de cada paso mayor:
`hsp387_mcp_pagination_it -- --test-threads=1` sobre el carril Dgraph propio
(http 19480 / grpc 19481) y `ci_suites` (11). El wire no cambia: no toca
`scripts/check-openapi.sh`.
