# Contrato OpenAPI del perfil preview parcial

## Una autoridad para este perfil

El perfil servido se deriva de las anotaciones de handlers y DTOs Rust
registrados por `create_api_doc()` en `src/openapi/mod.rs`. `served.json` es
**un snapshot generado**, no otra fuente editable: el exportador existente
`examples/export_openapi.rs` produce sus bytes deterministas. El build incrusta
esos bytes y los entrega en `GET /api-docs/openapi.json`; Swagger consume ese
mismo recurso. El gate contrasta exportación, snapshot, documento HTTP, versión
y digest.

El alcance actual es **16 operaciones documentadas**, incluida
`GET /api/v1/repositories` con página o repositorio por HRN. Es un catálogo
**parcial e inestable**, versión de contrato `0.1.0-preview.1`, separado del
dialecto OpenAPI 3.1 y de la versión del binario. El resto de operaciones V1 no
queda acreditado por este perfil: no se afirma cobertura exhaustiva de la API
ni estabilidad, ni se presenta un nuevo recuento de rutas accesibles.

Las formas y parámetros se describen desde los tipos y el parser reales. En
repositorios, las respuestas 200 son JSON; los errores actuales son `String`
con `text/plain; charset=utf-8` que contiene texto JSON. No se convierte ese
texto en un DTO JSON público ni se cambia el runtime para ajustar la documentación.
El registro en memoria no acredita persistencia durable.

## Validación y regeneración

La etapa `contract (openapi)` de `pipeline.kts` ejecuta
`scripts/check-openapi.sh`. Este gate valida **sólo el perfil preview derivado**:

- Usa una instalación existente de Redocly **2.90.0**, sin descargas ni
  instalación implícita, y con telemetría desactivada.
- Valida `served.json`, referencias e identidad de operaciones; conserva las
  severidades del validador y rechaza errores o informes incompletos.
- Ejecuta el exportador Rust y exige igualdad de bytes con el snapshot.
- Ejecuta las cuatro pruebas de catálogo y las dos del documento HTTP servido;
  cero pruebas pasadas no acredita el gate.

Con las dependencias y la herramienta fijada ya disponibles:

```bash
REDOCLY_CLI=/ruta/a/redocly-2.90.0/bin/cli.js bash scripts/check-openapi.sh
```

Para regenerar el snapshot, primero termina la exportación y después reemplaza
el archivo versionado; no lo edites durante Cargo:

```bash
mkdir -p target
cargo run --locked --offline --example export_openapi > target/openapi-preview.generated.json &&
  cp target/openapi-preview.generated.json docs/openapi/served.json
```

La suite activa `tests/hsp132_registry_list.rs` consume el documento HTTP servido
y contrasta sus formas, parámetros, estados y medios con el handler real. Su
fixture usa autenticador de pruebas, Cedar y almacenamiento RAM, no Graph/JWT ni
una prueba de durabilidad. Los clientes frontend manuales compilados no son SDKs
generados desde este perfil y no se han migrado aquí. `server.schema.json` de MCP
sigue siendo otro contrato activo, también sin migrar ni retirar.

## YAML conservado como referencia histórica

Se conservan `openapi.yaml`, `bundled.yaml`, `paths/`, `components/` y la
configuración histórica de Redocly. **No son una segunda autoridad del perfil
preview**. El gate ya no los valida, empaqueta ni exige sincronía con el bundle;
sus rutas y ejemplos no anuncian capacidades disponibles en el runtime.

La última validación del legado anterior a esta separación registró cero errores
y un warning `spec-ref-siblings` en `ModeCapability.conformance.description`.
Ese warning **no está resuelto** por dejar de ejecutar la validación del legado;
no se le atribuye un resultado nuevo ni se reduce su severidad retrospectivamente.
La paridad exhaustiva de contratos y la migración de los demás consumidores no
quedan acreditadas por este corte.

La CI es local con PipelineK. El gate no publica releases, paquetes, SDKs ni un
portal externo; esa publicación sigue siendo una decisión separada de la persona.
