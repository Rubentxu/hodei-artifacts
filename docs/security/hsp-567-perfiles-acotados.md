# HSP-567: bibliotecas con dependencias acotadas en Artifacts

Este documento registra cómo el perfil acotado de bibliotecas
(PROP-I-02) se aplica en Artifacts hoy y qué consumo queda pendiente
de publicación. Artifacts sigue consumiendo las versiones publicadas
`hodei-authz =0.1.2` y `hodei-hrn 0.2.1`; no se añaden dependencias
`path` entre repos hermanos ni se mueve el pin antes de que la
versión nueva exista de verdad en el registro.

## Perfil de ejecución declarado hoy

| Eje | Valor en Artifacts |
| --- | --- |
| Ejecución | Embebida: bibliotecas en el binario, decisión en proceso sin red |
| Autoridad de datos | Almacén local del despliegue (Dgraph/CAS vigentes) |
| Gestor de despliegue | Helm/directo según entorno |

Son ejes independientes: cambiar el gestor no cambia permisos ni
propiedad de datos. El perfil remoto (servicio HVP) no es un cambio
de flag: exige la transferencia de autoridad y datos de PROP-I-03.

## Dependencias acotadas (qué cambia en `hodei-authz` 0.1.3)

- La feature `local` (defecto) añade la evaluación Cedar en proceso.
  Sin ella, el crate compila sin enlazar el motor Cedar.
- La feature `hvp` declara la capacidad de cliente remoto sin
  arrastrar Cedar ni tipos de transporte; el adaptador gRPC vive con
  los SDK del servicio, tras el puerto común.
- `SecurityConfig::validate_for_startup` falla al arrancar si el
  binario no tiene la capacidad que exige su perfil: una
  configuración remota en un binario sin `hvp` no degrada en silencio
  a evaluación local.
- La API común (`AuthorizationPort` async junto al síncrono
  `Authorizer::decide`, decisión, vocabulario y configuración) no
  expone `tonic::Status`, mensajes protobuf ni `PolicySet`; el único
  método que exponía el conjunto de políticas del motor queda
  confinado al perfil local.
- Al deserializar, `SecurityConfig` y `FreshnessPolicy` aplican las
  mismas validaciones que los constructores: versión de esquema
  desconocida, cota de frescura prohibida para el perfil y ejes
  contradictorios se rechazan en la frontera serde.

En las bibliotecas `crates/hodei-policies` y `crates/kernel` no
existe ese enlace: no hay ningún uso de `CedarAuthorizer` en
`crates/hodei-policies`, cuyo único uso de `hodei-authz` es
`ActionId` en `playground_evaluate`
(`features/playground_evaluate/adapters/policy_evaluator.rs:17`),
y `crates/kernel` no depende de `hodei-authz`. Ambas usan
`cedar-policy` directo. El uso de `CedarAuthorizer` de la API
publicada 0.1.2 está en el crate raíz de la API (`src/bootstrap.rs`),
no en esas bibliotecas. Adoptar el puerto async común y la
configuración versionada es trabajo del consumo de 0.1.3, no de
esta entrega.

## Registros conservados (adaptador y migración explícita)

Los datos persistidos no se reescriben. El adaptador vigente es el
recién descrito en HSP-566: el HRN del kernel delega en el parser
canónico único de `hodei-hrn` (`Hrn::from_string`), de modo que el
borde HTTP acepta exactamente las formas que la autorización acepta,
y cualquier otra forma se rechaza en el borde en vez de reinterpretarse.
El adaptador histórico que preserva la cadena original de otros
sistemas llega con `hodei-hrn` 0.2.2; consumirlo exige esa versión
publicada y no se adelanta aquí con un path.

## Runtime, values y futuro CRD: mismas invariantes

La fuente única de invariantes es el contrato versionado de
`hodei-authz` (`SecurityConfig`: esquema, ejes separados, cotas por
perfil, precedencia). Hoy Artifacts lo expresa con sus propios
mecanismos equivalentes: el esquema del chart solo admite el perfil
`graph` y exige el bundle de autenticación/autorización cuando el
perfil lo requiere, y `config.rs` valida la configuración al
arrancar. Cuando se consuma 0.1.3, el runtime, los values y un
futuro CRD deben resolver al mismo `SecurityConfig` validado
(`validate()` más `validate_for_startup()`), sin invariantes
paralelas por superficie. Esa adopción queda **NOT_RUN** hasta la
publicación, con la causa y los pasos exactos abajo.

## Consumo pendiente de publicación (NOT_RUN)

Pasos exactos para desbloquear el consumo (sin push ni publicación
en esta sesión):

1. Publicar `hodei-hrn` 0.2.2 desde `hodei-security-contracts`:
   `cargo publish -p hodei-hrn` (dry-run ya verificado).
2. Publicar `hodei-authz` 0.1.3 desde `hodei-authz`:
   `cargo publish -p hodei-authz` (dry-run ya verificado; las
   constantes de `Makefile.publish` ya apuntan a las versiones
   reales). Orden: `hodei-derive` 0.1.0 ya está publicado.
3. En `hodei-artifacts`: fijar `hodei-authz = "=0.1.3"` en el
   `Cargo.toml` raíz y `hodei-hrn = "0.2.2"` donde esté fijado
   (raíz y `crates/kernel`), ejecutar
   `cargo update -p hodei-authz -p hodei-hrn`, y adoptar
   `SecurityConfig`, el puerto async común y la generación de
   recurso con sus tests.
4. El cliente remoto real contra HVP (gRPC) queda **NOT_RUN**:
   el repo `hodei-verified-permissions` no está clonado en este
   workspace y no se clona sin autorización expresa. El puerto
   común y la capacidad `hvp` están preparados y probados en
   `hodei-authz`; la compilación contra los SDK reales de HVP es
   de PROP-I-03.
