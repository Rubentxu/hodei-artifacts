# Contrato HTTP de Hodei Artifacts — candidato de revisión

Revisión de código `30c16b449f58b4c1aa3493ce0d6b805c62ac7d89`, 10 de diciembre de 2026. Estos documentos fijados por SHA no instalan ni habilitan endpoints. **No son una declaración de release estable.**

## Empezar

| Archivo | Alcance | Operaciones |
|---|---|---:|
| hodei-openapi-actual-2026-12-10.yaml | Código observado, incluidos protocolos nativos | 317 |
| hodei-openapi-objetivo-2026-12-10.yaml | Contrato integrado candidato; 22 operaciones propuestas no montadas | 339 |
| hodei-openapi-clientes-actual-2026-12-10.yaml | Gestión actual para evaluar generación de SDK | 79 |
| hodei-openapi-clientes-2026-12-10.yaml | Gestión objetivo para web, CLI y adaptador MCP | 101 |
| hodei-openapi-evolutivo-2026-12-10.yaml | Sólo nuevas operaciones | 22 |

El CSV `hodei-api-operaciones-2026-12-10.csv` indexa método, ruta, disponibilidad y fuente. `hodei-api-validacion-2026-12-10.json` registra comprobaciones y límites. Las vistas se generan desde los mismos fragmentos; no son contratos independientes para editar manualmente.

Los documentos usan OpenAPI 3.1.2. `1.0.0-rc.1` identifica el diseño del contrato objetivo, no una versión del servidor. Los servers son relativos al origen elegido por el operador. Los esquemas y operationIds están validados; compilación Rust, servidor y clientes reales: **NOT_RUN** en esta revisión.

## Interpretar los recuentos

317 = 79 operaciones de gestión/servicio + 238 operaciones de protocolos nativos. Las nativas incluyen 100 HEAD, alias, 4 rechazos intencionados y 5 operaciones APM experimentales. APM aquí es un protocolo de paquetes. Disponibilidad, permisos, modos de repositorio y flags son específicos de cada operación. La cobertura estática 128/128 se refiere a registros explícitos del router; no equivale a conformidad runtime ni a 317 funciones de negocio habilitadas.

La expansión de comodines describe la gramática observada. No debe usarse para regenerar el router nativo automáticamente. 70 operaciones tienen parámetros multisegmento y 29 tocan schemas explícitamente parciales. Los clientes nativos necesitan sus adaptadores de URL, bytes, framing y autenticación; la vista de gestión los excluye por ese motivo.

## Huecos que condicionan la estabilidad

1. El documento Utoipa servido registra 15 handlers; el bundle previo recoge 41 operaciones y no coincide con el router.
2. `/api/v1/repositories` mantiene un registro lógico en memoria en la composición revisada; es distinto del catálogo de artefactos.
3. Wire, errores y servicios mock de algunos clientes necesitan conciliación.
4. Configuración de catálogo, evidencia/grafo, observación, seguimiento de operaciones, tiering ejecutable y simulación/contrafactual requieren conexiones completas de aplicación, permisos y almacenamiento.
5. Las particularidades de método/capacidad HF, trabajo Galaxy y tipos/multisegmento nativos necesitan verificación focal antes de certificar clientes.

## Contrato objetivo

Las 22 propuestas cubren configuración GET/PATCH (2), revisión de candidatos MCP (2), evidencia (4), consulta de relaciones (1), auditoría/fuentes/uso/runtime/riesgo (5), reevaluación/seguimiento (2), plan/placement de tiering (4) y simulación/contrafactual (2). Las ampliaciones de capacidades y detalle se marcan por separado. Un registro MCP de descriptores no implementa por sí mismo el protocolo de herramientas MCP.

Cada operación propuesta incluye su estado, fuentes y condiciones de implementación. El cliente no declara su tenant, verificación o baseline fiable. El servidor obtiene identidad, comprueba autorización y produce el contexto de la decisión. Unknown, cobertura parcial y ausencia de observación se conservan explícitamente.

## Cierre de publicación

El trabajo de implementación debe establecer una autoridad del contrato y generar desde ella documento servido, bundle, vistas de clientes y mapa MCP. Publicar estos archivos no sustituye el endpoint Utoipa actual. La promoción requiere conformidad de rutas/wire, adaptadores productivos, efectos durables, permisos y pruebas focales. CI local/PipelineK, sin GitHub Actions.

El paquete es una reconstrucción auditada fijada por SHA, con anotaciones manuales de gramática y semántica. Una revisión nueva del código exige contrastarlas. El plan y las fichas de coordinación se entregan aparte para integrar en Backlog.md del Home; no se copian al repositorio de producto. Esta revisión no modifica código ni migraciones.

Fuentes: [router](https://github.com/Rubentxu/hodei-artifacts/blob/30c16b449f58b4c1aa3493ce0d6b805c62ac7d89/src/router.rs), [OpenAPI servido](https://github.com/Rubentxu/hodei-artifacts/blob/30c16b449f58b4c1aa3493ce0d6b805c62ac7d89/src/openapi/mod.rs), [composición](https://github.com/Rubentxu/hodei-artifacts/blob/30c16b449f58b4c1aa3493ce0d6b805c62ac7d89/src/app_state.rs), [OpenAPI 3.1.2](https://spec.openapis.org/oas/v3.1.2.html), [herramientas MCP](https://modelcontextprotocol.io/specification/2025-11-25/server/tools).
