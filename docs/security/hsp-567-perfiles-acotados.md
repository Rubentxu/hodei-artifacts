# HSP-567: bibliotecas con dependencias acotadas en Artifacts

Este documento registra cómo el perfil acotado de bibliotecas
(PROP-I-02) se aplica en Artifacts hoy y el consumo de las versiones
publicadas. Artifacts consume `hodei-authz =0.1.3` y
`hodei-hrn 0.2.2` desde el registro de crates.io; no se añaden
dependencias `path` entre repos hermanos.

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
`cedar-policy` directo. El uso de `CedarAuthorizer` está en el
crate raíz de la API (`src/bootstrap.rs`), no en esas bibliotecas.
El pin a 0.1.3 ya está consumido en Artifacts y compila contra esa
versión; adoptar el puerto async común y la configuración
versionada en el runtime de Artifacts es el paso siguiente y no lo
realiza el repin.

## Registros conservados (adaptador y migración explícita)

Los datos persistidos no se reescriben. El adaptador vigente es el
recién descrito en HSP-566: el HRN del kernel delega en el parser
canónico único de `hodei-hrn` (`Hrn::from_string`), de modo que el
borde HTTP acepta exactamente las formas que la autorización acepta,
y cualquier otra forma se rechaza en el borde en vez de reinterpretarse.
El adaptador histórico que preserva la cadena original de otros
sistemas llega con `hodei-hrn` 0.2.2, ya publicado y fijado en
Artifacts (`"0.2.2"`) desde el registro, sin dependencias `path` a
repos hermanos.

## Runtime, values y futuro CRD: mismas invariantes

La fuente única de invariantes es el contrato versionado de
`hodei-authz` (`SecurityConfig`: esquema, ejes separados, cotas por
perfil, precedencia). Hoy Artifacts lo expresa con sus propios
mecanismos equivalentes: el esquema del chart solo admite el perfil
`graph` y exige el bundle de autenticación/autorización cuando el
perfil lo requiere, y `config.rs` valida la configuración al
arrancar. Con el pin a 0.1.3 ya consumido, el runtime, los values y
un futuro CRD deben resolver al mismo `SecurityConfig` validado
(`validate()` más `validate_for_startup()`), sin invariantes
paralelas por superficie. Esa adopción en el runtime de Artifacts
queda como paso siguiente: el repin por sí solo no la realiza, y la
publicación ya no es el bloqueo.

## Consumo de las versiones publicadas

Pasos realizados para consumir las versiones publicadas:

1. `hodei-hrn` 0.2.2 está publicado en crates.io desde
   `hodei-security-contracts`.
2. `hodei-authz` 0.1.3 está publicado en crates.io desde
   `hodei-authz`. Orden: `hodei-derive` 0.1.0 ya está publicado.
3. En `hodei-artifacts`: fijado `hodei-authz = "=0.1.3"` en el
   `Cargo.toml` raíz (`[workspace.dependencies]`) y
   `hodei-hrn = "0.2.2"` donde estaba fijado (raíz en
   `[dev-dependencies]` y `crates/kernel`), conservando el estilo
   de rango existente de cada pin. Ejecutado
   `cargo update -p hodei-authz -p hodei-hrn`: `Cargo.lock`
   resuelve ambas versiones desde
   `registry+https://github.com/rust-lang/crates.io-index`, sin
   `path` locales. La adopción de `SecurityConfig`, el puerto
   async común y la generación de recurso en el runtime de
   Artifacts queda como paso siguiente (véase arriba).
4. El cliente remoto real contra HVP (gRPC) queda **NOT_RUN**:
   el repo `hodei-verified-permissions` no está clonado en este
   workspace y no se clona sin autorización expresa. El puerto
   común y la capacidad `hvp` están preparados y probados en
   `hodei-authz`; la compilación contra los SDK reales de HVP es
   de PROP-I-03.
