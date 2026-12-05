# El stack aprobado: un recorrido reproducible

Este directorio es el **ejemplo** que el recorrido de HSP-381 camina. No es
una decoración: sus ficheros son los *pins* que los clientes verifican, y un
pin que no coincide con los bytes que el despliegue sirve hace fallar el
recorrido.

El ejemplo tiene tres piezas y tres clientes, uno por pieza:

| Pieza | Cliente | Fichero que la ancla |
| --- | --- | --- |
| una herramienta (`hodei-hello` 1.0.0) | `mise` | `mise.toml` + `mise.lock` |
| una skill (`acme/web-skills` 1.0.0) | `apm` | `apm.yml` + `apm.lock.yaml` |
| un servidor MCP (`acme/weather` 1.0.0) | el consumidor del registro | `mcp/server.json` |

## Qué hay que saber antes de ejecutarlo

- **La dirección del despliegue no está en los ficheros.** Los tres usan
  `{{ env.HODEI_BASE_URL }}`, así que el mismo ejemplo funciona en cualquier
  despliegue y la dirección no es un pin.
- **La credencial tampoco.** `mise` la toma de un `.netrc` (modo `0600`) y
  `apm` de la configuración del cliente; ninguno de los dos la escribe en el
  manifiesto, en el lockfile ni en la línea de órdenes.
- **Los pins son digests.** `mise.lock` fija el `sha256` de la release,
  `apm.lock.yaml` fija el `sha256` del archivo que el registro sirvíó y el
  `sha256` del `SKILL.md` desplegado, y `mcp/server.json` fija el
  `fileSha256` del paquete npm.

## Cómo se ejecuta

El recorrido no es un script suelto: es el test
`tests/hsp381_approved_stack_it.rs` de este repositorio, que levanta un
despliegue efímero, publica las tres piezas, camina el ejemplo con los tres
clientes reales, repite el paseo con la caché del cliente vacía y la red
externa cerrada, y después revoca la aprobación y comprueba qué cambia.

```sh
# El alpha de Dgraph del carril, y las credenciales de su administrador.
export HODEI_GRAPH_IT_ENDPOINT=127.0.0.1:19421
export HODEI_GRAPH_IT_ADMIN=127.0.0.1:19420
export HODEI_GRAPH_IT_USER=groot
export HODEI_GRAPH_IT_PASSWORD=password
export HODEI_REQUIRE_IT=1

cargo test --test hsp381_approved_stack_it -- --test-threads=1
```

El test **no ejecuta** nada que venga de un descriptor, de un manifiesto o de
una skill: instala y verifica por digest, y la verificación es la prueba.

## Qué demuestra cada paso

1. **`mise` instala la herramienta.** El cliente resuelve la release contra
   `mise.lock`, descarga el tarball y comprueba el `sha256` del lockfile. Si
   el despliegue sirve otros bytes, la instalación falla.
2. **`apm` instala la skill.** El cliente resuelve la dependencia del
   `apm.yml`, verifica el `resolved_hash` del `apm.lock.yaml` y despliega el
   `SKILL.md`; con `--frozen` acepta el lockfile del ejemplo tal cual y dice
   que verificó los ficheros desplegados.
3. **El consumidor MCP obtiene el descriptor y el artefacto.** Descubre el
   servidor en el subregistro, lee su descriptor versionado, comprueba que el
   `fileSha256` declarado es el digest de los bytes que descarga e instala
   esos mismos bytes con `npm`.
4. **El paseo se repite** con la caché del cliente vacía y la red externa
   cerrada (el proxy y el bucle local): los tres digests instalados son los
   mismos.
5. **El catálogo responde** qué sabe: el digest, el origen (`published`), la
   aprobación (`trust`), el perfil de evidencia (la cápsula) y las
   dependencias **explícitas** que declara el manifiesto del descriptor.
6. **La revocación cambia lo que resuelve.** La release revocada deja de
   responder (`404`), `mise` deja de poder instalarla, y el catálogo la
   esconde igual que la superficie de contenido. La revocación de la
   aprobación del paquete npm, en cambio, deja los bytes en el canal abierto
   pero marca el artefacto como `quarantined` — y el consumidor que nombra
   ese digest sigue siendo consultable.

## Lo que este ejemplo no promete

- **No instala ningún modelo** y **no instala ningún MCP remoto**: solo
  descarga y verifica bytes versionados.
- **No inventa un grafo de ejecución.** Los «consumidores conocidos» son los
  descriptores que **nombran** un digest, no una traza de lo que se ejecutó.
- **No es un orquestador nuevo.** Usa las superficies que ya existen: el
  registro de npm, el de APM, el de MCP y las de catálogo y confianza.
