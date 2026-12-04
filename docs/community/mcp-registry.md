# Registro de descriptores MCP

Hodei ofrece un subregistro privado de descriptores `server.json` basado en el contrato de lectura MCP Registry v0.1. Es un índice de descubrimiento, no un formato de paquete ni un ejecutor de servidores MCP. La capacidad se expone separada de los formatos físicos de repositorio.

## Contrato

La API implementa las rutas de lectura/listado, detalle y versiones del contrato v0.1, con filtros y paginación, además de `POST /v0.1/validate` para validar un descriptor. La publicación es administrativa y está protegida por autenticación y autorización Cedar. El namespace del descriptor queda asociado a la cuenta que lo publica; no debe interpretarse como una identidad autenticada por el publisher oficial de MCP.

El namespace se deriva del `AccountId` respetando mayúsculas y minúsculas y sustituyendo cada `_` por `.`; los demás caracteres se conservan. Por ejemplo, `Acme`, `acme`, `acme_team` y `acme-team` producen respectivamente `Acme`, `acme`, `acme.team` y `acme-team`. La transformación es reversible porque `.` no es válido en un `AccountId`. Se admiten identificadores de hasta 128 caracteres, incluidos guiones bajos consecutivos (puntos consecutivos en el namespace).

Esta regla cambia la normalización anterior: los descriptores publicados con el namespace antiguo de cuentas con mayúsculas o `_`, o con guiones finales, pueden necesitar migración. No hay alias ni migración automáticos: antes de actualizar hay que inventariar y resolver las colisiones existentes y migrar los descriptores de forma explícita; no debe asumirse compatibilidad de lectura o publicación para sus nombres antiguos.

Los descriptores se validan y pueden referenciar paquetes alojados en Hodei. Si un paquete está alojado, la referencia se resuelve contra el artefacto existente y su digest se comprueba; una URL HTTP remota o una referencia a un paquete externo se mantiene explícitamente como externa, no se presenta como contenido alojado ni se copia al CAS.

## Límites

- La compatibilidad comprobada es de protocolo con MCP Registry v0.1. No se afirma integración nativa con el SDK/cliente oficial ni autenticación de publishers oficiales.
- Hodei descubre descriptores; no ejecuta herramientas ni servidores MCP y no almacena credenciales de estos.
- Se referencian los formatos de paquete ya existentes. Este subregistro no crea un formato de repositorio ni otro formato de paquete.
- Cargo y NuGet alojados se verifican contra el repositorio y la ruta de descarga indicados; las referencias locales a repositorios proxy o de grupo se rechazan explícitamente porque su resolución gobernada todavía no está verificada por este registro. El schema fijado permite `cargo` como cadena de `registryType`, aunque no lo enumere entre sus ejemplos.
- Las referencias MCPB locales a Raw se rechazan con `422`: Raw registra el digest como versión de catálogo y no aporta una asociación confiable entre la versión MCPB declarada y el artefacto. Comprobar la ruta y el digest no demuestra esa asociación, que tampoco puede inferirse de la ruta sin un contrato adicional. Esta restricción es un bloqueo de la funcionalidad MCPB alojada, no su implementación; las referencias MCPB externas siguen siendo externas y no verificadas.

La cobertura automatizada de publicación autenticada, namespace/permisos, validación, paginación, distinción entre referencias externas y artefactos alojados, y descubrimiento/obtención de un paquete npm por un consumidor de protocolo está en `tests/hsp372_mcp_registry.rs`.
