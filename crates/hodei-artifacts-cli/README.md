# hodei-artifacts-cli — cliente fino de terminal

Cliente de terminal sobre el perfil de aplicación que el servidor ya
sirve. No define DTOs nuevos, no envuelve las respuestas en un sobre
propio y no toca el contrato servido (82 operaciones intactas): pide,
recibe el cuerpo tal cual y lo escribe en `stdout`.

El crate tiene dos piezas:

- `src/lib.rs` — núcleo SDK reutilizable: un cliente con base URL y
  Bearer configurables, `x-request-id` propio por invocación y un error
  tipado que conserva estado, `error`, `message` y correlación.
- `src/main.rs` — el binario `hodei-artifacts-cli`, con un parser de
  argumentos manual y seis subcomandos de lectura.

## Uso

```sh
export HODEI_ARTIFACTS_TOKEN=...          # obligatorio, solo por entorno
export HODEI_ARTIFACTS_BASE_URL=http://localhost:8080   # opcional

hodei-artifacts-cli capabilities
hodei-artifacts-cli search text=abc limit=5
hodei-artifacts-cli repositories
hodei-artifacts-cli repository <nombre>
hodei-artifacts-cli evidence <id>
echo '{"subject":"hrn:..."}' | hodei-artifacts-cli investigate
hodei-artifacts-cli investigate cuerpo.json
hodei-artifacts-cli --verbose capabilities
hodei-artifacts-cli --base-url http://otro-host:8080 capabilities
```

| Subcomando | Ruta servida | Notas |
| --- | --- | --- |
| `capabilities` | `GET /api/v1/capabilities` | Qué sirve este despliegue |
| `search k=v ...` | `GET /api/v1/search` | Pares passthrough; el servidor decide qué filtros existen |
| `repositories` | `GET /api/v1/catalog/repositories` | Los que la cuenta puede leer |
| `repository <nombre>` | `GET /api/v1/catalog/repositories/{name}/configuration` | El detalle por repositorio que el contrato sirve (configuración efectiva redactada); la ruta desnuda `…/{name}` no se sirve |
| `evidence <id>` | `GET /api/v1/evidence/{id}` | Evidencia con su trazabilidad |
| `investigate [fichero]` | `POST /api/v1/investigations` | Cuerpo JSON verbatim desde fichero o stdin (`-` también es stdin) |

## Autenticación

El token solo viaja por la variable de entorno
`HODEI_ARTIFACTS_TOKEN`. Nunca se acepta como argumento: un token en
`argv` seria visible en la lista de procesos (`--token` se rechaza siempre).
Sin token no se envia ninguna peticion: la invocación falla antes de
tocar la red. No hay flujo de login en este corte.

## Salida y códigos de salida

- Éxito: `stdout` = cuerpo JSON tal cual del servidor, sin envolver ni
  inventar éxito.
- Error: `stdout` vacío; `stderr` = un objeto JSON
  `{"error":…,"message":…,"correlation_id":…,"status":…}`.
- Progreso solo a `stderr` y solo con `--verbose`.
- Verbose + error: `stdout` vacío; `stderr` lleva primero la línea de
  progreso de `--verbose` y después el único JSON de error (los
  consumidores deben leer la última línea).

| Código | Significado |
| --- | --- |
| 0 | éxito (incluida la ayuda con --help) |
| 1 | Uso incorrecto, falta el token o fallo de transporte (nada respondió) |
| 2 | El servidor respondió HTTP 4xx (401, 403, 404…) |
| 3 | El servidor respondió HTTP 5xx o 503 |

Un 404 se trata como lo que es: por ejemplo, con la superficie de
investigación apagada el servidor responde 404 a
`POST /api/v1/investigations`, y el cliente sale con código 2 y el
error en `stderr`, nunca con un éxito vacío.

Cada invocación lleva su propio `x-request-id`; el servidor acepta el
del llamante como correlación, y el error conserva esa correlación
(desde el cuerpo `correlation_id` si el cuerpo la trae, si no desde el
id enviado).

## Limitación honesta

Este corte es un **subperfil de lectura**: seis operaciones de consulta
sobre REST directo, sin herramientas MCP y sin tocar el catálogo
servido. La correlación con la superficie web (sesión, navegador) queda
fuera de este corte: el cliente conserva su correlación HTTP por
invocación, pero no abre ni reutiliza ninguna sesión web.
