# El contrato del registro oficial de MCP, medido

Este documento es la **medida** del contrato del registro oficial de MCP
(`registry.modelcontextprotocol.io`) que el espejo de HSP-380 replica. No es
una interpretación: cada afirmación de aquí está respaldada por una
petición real al upstream, y la salida está en
[`evidence/mcp-registry-upstream-hsp380.txt`](../../evidence/mcp-registry-upstream-hsp380.txt).

- **Fecha de la medición:** 2026-12-05.
- **Upstream medido:** `https://registry.modelcontextprotocol.io`
  (versión `1.8.21`, commit `7e39f2d4fc2c67cf5295fe3ae04fe23d52e85c99`).
- **Fuente documental del upstream:** `modelcontextprotocol/registry`, en
  `docs/reference/api/official-registry-api.md` y
  `docs/reference/api/generic-registry-api.md`.
- **Alcance:** el subconjunto que el espejo necesita: **lectura**. El espejo
  **no escribe** en el upstream.

## Las rutas de lectura

| Ruta | Qué hace |
| --- | --- |
| `GET /v0.1/servers` | Lista **un registro por versión de servidor**, con paginación por cursor. |
| `GET /v0.1/servers/{serverName}/versions` | Historial de versiones de un servidor. |
| `GET /v0.1/servers/{serverName}/versions/{version}` | Detalle de una versión (`version` admite `latest`). |

`serverName` y `version` van **URL-encoded** en el camino
(`/v0.1/servers/ac.compare%2Fair-conditioners/versions` → `200`). La respuesta
es `application/json`. La lectura **no exige autenticación**.

**Lo que el upstream no declara y sí existe.** El `openapi.yaml` del upstream
no declara `/v0.1/ping`, `/v0.1/version` ni `/v0.1/health`, pero los tres
responden `200` (`{"pong":true}`, `{"version":"1.8.21",…}`,
`{"status":"ok",…}`). `/v0.1/validate` responde `404`: no existe como ruta.
El espejo **no depende** de ninguno de los cuatro: son comprobaciones de
salud del servicio del upstream, no parte del contrato de lectura.

## Los filtros de `GET /v0.1/servers`

Son la clave de la sincronización incremental, y cada uno se midió:

| Filtro | Qué hace | Medido |
| --- | --- | --- |
| `updated_since` | RFC3339 (`2025-08-07T13:15:04.280Z`): servidores actualizados después de esa fecha. | `?updated_since=2026-11-01T00:00:00Z&limit=50` → 50 registros con `active`, `deprecated` **y** `deleted`. |
| `search` | Subcadena **no sensible a mayúsculas** sobre el nombre. Exige **tres caracteres** tras recortar espacios. | `?search=ab` → `422` con `{"title":"Unprocessable Entity","status":422,"detail":"search must contain at least 3 characters after trimming surrounding whitespace"}`. `?search=abc` → `200`. |
| `version` | `latest` o una versión exacta (`1.2.3`). | `?version=latest` → solo la versión marcada `isLatest`. |
| `include_deleted` | Por defecto `false`, pero **pasa a `true` automáticamente cuando se envía `updated_since`**. | Es lo que hace el upstream para sincronización incremental: con `updated_since` salen registros `deleted` **sin** pedir `include_deleted=true`. |
| `limit` | Registros por página. | `?limit=0` → `422` (`expected number >= 1`); `?limit=101` → `422`. |
| `cursor` | La página siguiente. | Ver abajo. |

Los filtros **se combinan** y funcionan con la paginación por cursor.

Una búsqueda corta **nunca** se trata como un listado sin filtro: el upstream
la rechaza con `422` **antes de tocar la base de datos**.

## La paginación

- El cursor es **opaco**: se reenvía tal cual, nunca se construye a mano.
- La respuesta trae `metadata.nextCursor`; `null` o vacío = no hay más.
- Al seguir `nextCursor` hay que **mantener los mismos filtros**.
- El formato observado del cursor es `nombre:versión` (`ac.inference.sh/mcp:1.0.0`),
  pero es **opaco**: un cursor que no se entiende no es un error, se ignora y
  el listado arranca donde le toca.

La forma de la respuesta:

```json
{
  "servers": [
    { "server": { "$schema": "…/server.schema.json",
                  "name": "ac.compare/air-conditioners",
                  "description": "US air conditioners, heat pumps and space heaters in stock, …",
                  "title": "compare.ac: US air conditioner, heat pump and space heater prices",
                  "version": "1.0.0",
                  "websiteUrl": "https://compare.ac/ai-assistants",
                  "remotes": [ { "type": "streamable-http", "url": "https://compare.ac/api/mcp" } ] },
      "_meta": { "io.modelcontextprotocol.registry/official": {
          "status": "active",
          "statusChangedAt": "2026-11-26T09:35:04.346359Z",
          "publishedAt": "2026-11-26T09:35:04.346359Z",
          "updatedAt": "2026-11-26T09:35:04.346359Z",
          "isLatest": false } } }
  ],
  "metadata": { "nextCursor": "ac.inference.sh/mcp:1.0.0", "count": 3 }
}
```

## El orden del listado y la trampa de la `latest`

Son **dos cosas distintas**, y confundirlas es el error más caro de este
contrato.

- **El listado va por texto.** Se ordena por nombre de servidor y luego por
  **cadena de versión**, en ascendente. Medido, en `ai.a1lane/a1lane`:
  `1.10.0, 1.12.0, 1.13.0, 1.15.0, 1.5.0, 1.6.0, 1.6.1, 1.7.0, 1.8.0, 1.9.0`.
  `1.15.0` va **antes** que `1.5.0`. En 600 registros paginados del upstream,
  **ningún** servidor tiene su lista de versiones fuera de ese orden textual.
- **La marca `isLatest` la calcula el servicio por precedencia.** En el mismo
  servidor, la marca está en `1.15.0`, que es la **mayor por precedencia**, y
  **no** en la primera de la lista. En los mismos 600 registros, el servidor
  cuya versión mayor por precedencia no está marcada como `latest` es **0**.

> «No trates el primer resultado de un servidor como su última versión.»

Esto **no contradice** lo que ya hace el subregistro de HSP-372: HSP-372
elige la `latest` por **precedencia semver** (medido en la fuente Go del
upstream: `pickLatestVersion` / `CompareVersions`), y esa regla ya está
medida con vectores en
`crates/hodei-catalog/src/mcp/upstream_versioning_vectors.yaml`. El *listado*
va por texto; la *marca* la calcula el servicio por precedencia. El espejo
**no importa el orden textual del documento como si fuera la regla de la
`latest`**: conserva la marca `isLatest` que el upstream ya calculó, y no la
recalcula.

## El estado (`status`) y la retirada

`status` vale `active`, `deprecated` o `deleted`:

- `active` — visible en los listados por defecto.
- `deprecated` — visible, con un mensaje de advertencia (`statusMessage`).
- `deleted` — **oculto** de los listados por defecto (se ve con
  `include_deleted=true`, y se ve solo con `updated_since`, que lo implica).

Medido, los tres estados aparecen en la misma página cuando se filtra por
`updated_since`: `{active: 43, deprecated: 1, deleted: 6}`.

**Una versión deprecada (o retirada) puede seguir siendo la `latest`.**
Medido: con `?version=latest&updated_since=2026-11-01T00:00:00Z&limit=100`,
`agency.ottobot/licensed-house-painters` versión `0.1.3` aparece con
`status: "deleted"` (`statusMessage`: «Demand test ended at its 2026-11-24
gate; server retired.») y es la versión `latest` de su servidor. Por eso un
cliente que quiera **solo** servidores activos tiene que comprobar **además**
`status == "active"`: la marca `isLatest` no basta.

Para elegir una versión activa anterior hay que inspeccionar el historial del
servidor y **aplicar la propia política**: filtrar la `latest` **no**
selecciona un sustituto automáticamente.

El upstream también expone `PATCH /v0.1/servers/{name}/versions/{version}/status`
(cuerpo `{status, statusMessage?}`, `statusMessage` de 500 caracteres máximo y
**prohibido cuando `status` es `active`**) y `PATCH /v0.1/servers/{name}/status`
para todas las versiones. **El espejo no escribe en el upstream**: sincroniza
de lectura, y la retirada la refleja, no la produce.

## Lo que el espejo deduce de esta medida

1. **La sincronización incremental es `updated_since`, no `include_deleted`.**
   El `include_deleted` implícito del upstream es lo que hace posible **no
   perder las retiradas**: si el espejo pidiera el listado normal, una
   versión retirada desaparecería sin que nadie se entere.
2. **El cursor se guarda y se reenvía, no se construye.** Es opaco.
3. **La `latest` no se recalcula.** Se conserva la marca del upstream.
4. **El estado se comprueba por `status`, no por `isLatest`.** Una versión
   retirada se retira del listado privado aunque el upstream la marque como
   `latest`.
5. **El orden textual del listado no decide nada.** El espejo conserva el
   `name`, el `version` y el `schema` del documento del fabricante, y ordena
   su propio listado con su propia regla.

## Límites de esta medición

- Se midió el upstream **en producción** el 2026-12-05: su contenido cambia
  (el conjunto de servidores y sus versiones grows y se retira). Lo que se
  declara aquí es **la forma del contrato**, y la forma es estable; los
  **datos** de una corrida concreta no son.
- No se midió la escritura (`POST`/`PUT`/`PATCH` de publicación): el espejo
  no escribe, y una escritura medida sería una capacidad que este documento
  no declara.
- El `openapi.yaml` del upstream no declara `ping`, `version` ni `health`;
  que respondan `200` no los convierte en parte del contrato de lectura.
