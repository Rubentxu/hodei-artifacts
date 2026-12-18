# Autenticación y autorización de producción

HSP-20 conecta el binario/configuración real con un `PrincipalAuthenticator` JWT y un `Authorizer` Cedar validado contra schema. Sin ese bundle el arranque sigue fail-closed.

## Configuración

El bundle exige `auth_issuer`, `auth_audience`, `authorization_policy_path` y `authorization_schema_path`, más **exactamente uno** de `auth_jwt_secret` (HS256) o `auth_jwks_path` (RS256/ES256 con JWKS local):

```toml
[security]
# Opción A: HS256
auth_jwt_secret = "..."
# Opción B: JWKS local (RS256/ES256)
# auth_jwks_path = "config/jwks.json"

auth_issuer = "https://issuer.example"
auth_audience = "hodei-artifacts"
authorization_policy_path = "config/examples/policies.cedar"
authorization_schema_path = "config/examples/schema.json"
```

Variables equivalentes:

```text
HODEI_SECURITY__AUTH_JWT_SECRET
HODEI_SECURITY__AUTH_JWKS_PATH
HODEI_SECURITY__AUTH_ISSUER
HODEI_SECURITY__AUTH_AUDIENCE
HODEI_SECURITY__AUTHORIZATION_POLICY_PATH
HODEI_SECURITY__AUTHORIZATION_SCHEMA_PATH
```

- El secreto y la ruta JWKS se redactan/no serializan; los errores no incluyen tokens, secretos ni claves.
- Un bundle incompleto, con ambos métodos o con strings vacíos falla **antes** de abrir la base de datos.
- El bundle Cedar se lee del disco y se valida con `CedarAuthorizer::from_policies` y el schema; una política o schema inválido impide arrancar.
- `config/examples/` contiene un ejemplo mínimo de política y schema; el operador debe adaptarlo a sus cuentas/acciones.

## Flujo

```text
Authorization: Bearer <JWT>
  -> signature (HS256 o JWKS)
  -> iss, aud, exp, sub presentes
  -> sub HRN + account (deben coincidir)
  -> VerifiedPrincipal/VerifiedContext
  -> CedarAuthorizer (policy bundle + schema)
  -> handler de repositorio o admin
```

Los repositorios exigen `Artifacts::Action::"ReadRepository"`/`"CreateRepository"`; la administración exige `Admin::Action::"AccessAdminApi"` con recurso `AdminApi/<método>-<ruta>` (por ejemplo `get-schemas-load`). El gate administrativo solo se abre con `admin_api_enabled=true` y este bundle inyectado.

## Las acciones que el bundle tiene que declarar

El servicio no arranca si el bundle no declara las acciones con las que
decide. No es una comprobación de forma: Cedar no puede decidir sobre una
acción que el esquema no conoce, y el bundle se quedaría sin poder
contestar a las superficies que sí están montadas.

Siempre: `Artifacts::Action::"ReadRepository"`,
`"CreateRepository"`, `"ReadCapsule"` y `"DownloadAsset"`. Esta última la
piden la búsqueda del catálogo y la vista de detalle de un paquete, que
están montadas siempre: un bundle sin ella arranca y después responde
`500` en cada búsqueda, que es peor que no arrancar.

Con `admin_api_enabled`: `Admin::Action::"AccessAdminApi"`. Con las
superficies de contenido RAW u OCI: `Artifacts::Action::"UploadAsset"`,
porque esas superficies **escriben** y sin la acción de subida el bundle
no podría decidir sobre un `push`.

El ejemplo de `config/examples/` declara las cuatro de siempre.

## Rotación

- Con HS256: el secreto se lee al arrancar. Para rotar, despliega el nuevo secreto y reinicia; no hay recarga en caliente ni ventana de doble secreto. Planifica la rotación antes de la expiración de los tokens emitidos o emite tokens nuevos tras el reinicio.
- Con JWKS: publica la nueva clave en el JWKS con un `kid` distinto antes de emitir tokens con ella; el verificador elige por `kid`. Retira la clave antigua cuando sus tokens hayan expirado.
- Ambos métodos requieren reiniciar el proceso para releer el fichero.

## Verificación

`tests/production_auth.rs` (9 tests):

1. bootstrap HS256 + Cedar: POST repositorio `201`, GET `200`, admin `200`;
2. token válido sin política → `403`;
3. audiencia incorrecta, caducado y firma corrupta → `401`;
4. configuración parcial → bootstrap falla;
5. `sub` de otra cuenta con claim `acme` → `401`;
6. admin habilitado sin token → `401`;
7. JWKS RS256 autentica y HS256 se rechaza con JWKS configurado;
8. issuer incorrecto y política Cedar inválida → rechazo/fallo de bootstrap;
9. secreto vacío y schema inválido → bootstrap falla.

## Límites

- El bundle bearer no hace descubrimiento OIDC ni recarga de JWKS; su JWKS es local y se lee al arrancar. (El login de navegador sí hace descubrimiento al arrancar: véase la sección siguiente.)
- El binario sin bundle sigue fail-closed para no romper desarrollo/tests.
- El almacén de repositorios sigue en memoria (HSP-21).

## Login humano OIDC en navegador (HSP-570)

El bloque `security.authentication` declara el login de navegador con
autorización-código + PKCE contra un IdP externo, a través del crate
publicado `hodei-authn 0.1.0`. Es ortogonal al bundle de arriba: el
*audience* del `id_token` de login es el `client_id`, no la audiencia
del resource-server.

La declaración es todo-o-nada: `provider=oidc` junto con `issuer`,
`client_id`, `redirect_uri`, fuente de claves y rotación, o el arranque
falla nombrando las variables que faltan. Exactamente una fuente de
claves: `remote-jwks` (con `jwks_url`; rotación `reload`, por refresco
de la caché acotada del crate), `local-jwks-file` (con `jwks_path`;
rotación `restart`) o `hs256` (secreto de firma por referencia a un
Secret; rotación `restart`). Los secretos llegan solo por referencia;
ningún valor se escribe en ficheros ni aparece en errores o registros.

Al arrancar, si el bloque está declarado, el binario:

- obtiene el documento de descubrimiento del emisor y exige que su
  `issuer` coincida byte a byte con el declarado; si no coincide, o el
  emisor no es alcanzable, el arranque falla con la causa exacta;
- para `remote-jwks`, exige que la URL JWKS declarada coincida con el
  `jwks_uri` del descubrimiento;
- monta `GET /auth/login` y `GET /auth/callback` (las rutas del crate).
  Sin declarar el bloque, esas rutas no existen (404).

La disciplina de URLs (https, http solo en loopback, sin fragmento ni
userinfo, sin `?` en el emisor) es la del crate
(`ProviderConfig::validate` al cablear), no un espejo local.

### Límites operativos que hay que conocer

- **Una sola réplica.** El almacén de transacciones de login es el del
  crate, en memoria y por proceso. Un login iniciado en una réplica y
  cuyo callback caiga en otra encuentra la transacción consumida y
  falla cerrado (401). No declares varias réplicas con login activo
  hasta que exista un almacén compartido.
- **Sin autoridad de enlaces todavía.** IAM (`hodei-iam`) aún no tiene
  tabla ni puerto de enlace `(issuer, subject)`, así que hoy ningún
  callback puede resolverse: todo login verificado se rechaza como no
  enlazado y el arranque lo declara en un registro de nivel error. No
  se inventa ningún enlace, y menos por el claim de email. Cuando IAM
  tenga esa autoridad, el cableado cambia en un solo punto
  (HSP-571): el resolver que bootstrap inyecta.
- **Sin sesión todavía.** Tras un callback verificado (hoy inalcanzable
  por lo anterior) se registra el principal verificado y se redirige
  a `/`; no se emite cookie ni sesión (HSP-571). Los tokens del
  intercambio nunca se registran ni se devuelven al navegador.
