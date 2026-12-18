# HSP-566: vocabulario, autoridad y garantías en Artifacts

Este documento registra cómo el vocabulario unificado de la convergencia
(contratos `hodei-hrn` y `hodei-authz`) se aplica en Artifacts hoy, y qué
consumo queda pendiente de publicación. Artifacts consume las versiones
publicadas `hodei-authz =0.1.2` y `hodei-hrn 0.2.1`; no se añaden
dependencias `path` entre repos hermanos para adelantarse a una publicación.

## Mapa dato → fuente en Artifacts

| Dato | Fuente autorizada hoy | Mecanismo |
| --- | --- | --- |
| Sujeto y cuenta del principal | Evidencia del token validada por `JwtAuthenticator` (emisor, audiencia y firma/JWKS configurados) | `verify_principal` produce el `VerifiedPrincipal`; el caso de uso solo recibe `VerifiedContext` |
| Grupos y atributos del principal | **Sin afirmar**: el token actual no aporta grupos ni atributos | `PrincipalClaims` sin grupos/atributos; asignarlos desde el token exige el contrato de autenticación de PROP-I-05, no una copia local |
| Cuenta, tipo y tags del recurso | Propietario del recurso (catálogo) | `ResourceScope` construido desde el descriptor del repositorio; si no puede construirse, el resultado es `Indeterminate` |
| Documentos y revisión de políticas | Bundle local de políticas | `CedarAuthorizer` de `hodei-authz`; la caché se invalida por generación del bundle |
| Membresías y rol efectivo | IAM (puertos del producto) | No hay sesión de rol consumida en esta entrega |
| Caller (workload) | Sin afirmar en HTTP de usuario | El caller de transporte no se confunde con el sujeto; el contrato completo es de PROP-I-03/09 |
| Resultado de negocio | El caso de uso que ejecutó la operación | Los handlers; la decisión de autorización nunca afirma el resultado |

Ninguna cabecera ni campo aportado por el cliente construye un
`VerifiedContext`: los handlers llegan a él únicamente a través de
`verify_principal` con el authenticator configurado.

## Tabla de decisión aplicada

Artifacts ya aplica la tabla que el contrato fija —solo `Permit` permite,
`Deny` e `Indeterminate` bloquean— en sus capas existentes:

- `BoundaryAuthorizer`: un `Indeterminate` de cualquier capa se propaga
  sin convertirse en permiso y sin consultar la otra capa cuando la base
  ya es indeterminada.
- `CachedAuthorizer`: un `Indeterminate` no se cachea nunca; se
  reevalúa y sigue bloqueando.
- Errores del motor Cedar (incluido atributo obligatorio ausente) son
  `Indeterminate(EvaluationError)`, no `Deny` ni `Permit`.

Evidencia existente en `src/authorization.rs`: `engine_error_becomes_indeterminate_and_blocks`,
`indeterminate_is_never_cached_and_stays_blocking` y
`deny_and_indeterminate_are_preserved`.

## Ejes de configuración en Artifacts

| Eje | Valor actual en Artifacts |
| --- | --- |
| Ejecución | Embebida (bibliotecas en el binario) |
| Autoridad de datos | Almacén local del despliegue (con los requisitos vigentes de Dgraph/CAS) |
| Gestor de despliegue | Helm/directo según entorno |

Son ejes independientes: cambiar el gestor no cambia permisos ni propiedad
de datos, y declarar el perfil remoto exige el procedimiento de
transferencia de autoridad y datos de PROP-I-02/03, no un simple cambio de
flag.

## Consumo pendiente de publicación (NOT_RUN)

Los tipos nuevos de `hodei-authz 0.1.3` (`SecurityConfig`, `PolicyBinding`,
`ResourceGeneration`, sesiones, frescura por perfil) y el adaptador
histórico de `hodei-hrn 0.2.2` están entregados y probados en sus repos,
con la versión preparada en sus `Cargo.toml`/`CHANGELOG.md`. Artifacts
**no** los consume todavía, porque hacerlo exige las versiones publicadas.
La generación de recurso, en particular, no debe confundirse con el
contador de generación del bundle de políticas de `CachedAuthorizer`:
aquel invalida decisiones cacheadas; esta distingue vidas de un mismo HRN
ante retirada y recreación.

Pasos exactos para desbloquear el consumo (fuera del alcance de esta
sesión: sin push ni publicación autorizados):

1. Publicar `hodei-hrn 0.2.2` desde `hodei-security-contracts`
   (`cargo publish` del crate `crates/hodei-hrn`).
2. Publicar `hodei-authz 0.1.3` desde `hodei-authz`. Ojo: el
   `Makefile.publish` tiene constantes de versión obsoletas
   (`VERSION`/`CORE_VERSION`); hay que actualizarlas a las versiones
   reales antes de usarlo, o publicar crate a crate con `cargo publish`.
3. En `hodei-artifacts`: fijar `hodei-authz = "=0.1.3"` en el `Cargo.toml`
   raíz y `hodei-hrn = "0.2.2"` donde esté fijado (`Cargo.toml` raíz y
   `crates/kernel`), ejecutar `cargo update -p hodei-authz -p hodei-hrn`
   y adoptar los tipos (`SecurityConfig`, generación en `ResourceRef`,
   `PolicyBinding`) con sus tests.
4. El repo `hodei-audit-trail` no está clonado en este workspace: cuando
   lo esté, su adaptador debe consumir `HistoricalHrn` de `hodei-hrn`
   desde el lado canónico, conservando la cadena original de Audit Trail.

Hasta completar el paso 3, todo consumo de esos tipos en Artifacts queda
declarado **NOT_RUN** con esta causa, nunca como PASS.
