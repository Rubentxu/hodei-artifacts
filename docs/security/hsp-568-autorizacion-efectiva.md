# Autorización efectiva: perfiles, revisiones y operación (HSP-568)

Lo que se administra es lo que protege el negocio. Este documento fija,
por perfil, qué se ejecuta, quién escribe, cómo se instala/actualiza/
revierte/recupera y qué está realmente probado. Nada de lo declarado
aquí como no ejecutado debe presentarse como soporte.

## Perfiles declarados

| Perfil | Modo (`security.authorization.mode`) | Ejecución | Autoridad de datos | Estado real |
|---|---|---|---|---|
| Embebido | `embedded` (defecto) | Bibliotecas en el binario; evaluación Cedar en proceso sobre el bundle local | Almacén local del despliegue (Dgraph sigue siendo la autoridad de metadatos de Artifacts; el modo embebido no lo elimina) | **Soportado y probado**: el recorrido asignar → permitir → retirar → denegar se ejecuta sobre el evaluador Cedar real (`hodei-authz`), la puerta de garantías (el recorrido de retirada se prueba con la caché e invalidación ordenada del test; en producción el bootstrap envuelve `SharedAuthorizer` directo y la retirada se propaga por recarga/rollout del bundle) |
| Remoto (gRPC/HVP) | `grpc` | Decisiones en el servicio HVP; el consumidor usa el adaptador tras `AuthorizationPort` | Stores del servicio central | **Contrato declarado, ejecución NOT_RUN**: el chart exige endpoint, referencia de store, identidad de transporte (SecretRef), CA y plazo; el binario compila la capacidad `hvp` y la puerta de arranque la exige, pero el transporte gRPC real no está cableado (el repositorio `hodei-verified-permissions` no está clonado en este workspace). Un pod `grpc` se niega a arrancar con error explícito; **no** cae en silencio a evaluación local |
| Snapshot / proyección local | `snapshot` | — | — | **No soportado**: el schema del chart y el validador del producto rechazan el modo. No existe proyección local con vigencia declarada en este binario |

El perfil de autorización es ortogonal a la autoridad de almacenamiento
de contenido (StorageBinding) y a las restricciones de escalado del
CAS: elegir `grpc` no levanta el escritor único del CAS filesystem ni
habilita HPA bajo ese proveedor, y `graph.endpoint` sigue siendo el
endpoint del Alpha de Dgraph, nunca el del PDP.

## Revisión escrita/publicada/efectiva y permiso vinculado

Todo cambio de permisos atraviesa tres revisiones monótonas
(`effective <= published <= written`, tipo `EffectiveRevision`):

- **Escrita**: persistida. Un borrador no concede nada.
- **Publicada**: conjunto validado y activado para evaluación.
- **Efectiva**: revisión sobre la que los consumidores autorizan de
  hecho para el ámbito declarado.

Retirar un permiso es publicar una revisión nueva sin ese permiso:
la misma petición, con el mismo llamante y en el mismo instante, pasa
de `Permit` a denegación sobre el evaluador real con la puerta de
garantías. El test ejercita ese recorrido con la caché invalidada en
orden (primero se intercambian las políticas, después se invalida);
en producción no hay caché de decisiones: el bootstrap envuelve
`SharedAuthorizer` directo sobre el evaluador Cedar y retirar un
permiso se propaga publicando el bundle nuevo y recargando/rodando
los pods (el chart rueda por checksum del bundle, ver Operación). Un permiso ya emitido (`Permit`) queda vinculado a
cuenta, HRN y generación del recurso, acción y revisión efectiva; el
caso de uso re-verifica esa vinculación al actuar
(`execute_bound`/`verify_at_use`) y cualquier deriva bloquea como
`Indeterminate`, no como permiso reutilizable.

## Garantías, llamante y sujeto

La tabla de decisión es única en ambos perfiles: solo `Permit` sin
fallos de garantía autoriza; cualquier fallo domina incluso a un
`Deny` del motor y bloquea como `Indeterminate`.
`GuaranteedAuthorizerPort` (embebido) y `RemoteAuthorizationPort`
(remoto) calculan los fallos desde fuentes autorizadas —credencial
del workload llamante, cuenta derivada del HRN por el dueño del
recurso, generación y binding del almacén de políticas, frescura del
perfil, revocación de IAM— nunca desde atributos aportados por el
cliente invocante. Los puntos de entrada del caso de uso no aceptan
atributos del llamante ni elección de store: el contexto verificado
solo nace de `verify_principal`, y una entrada decodificada sin
verificar (`UnverifiedPrincipalInput`, con su flag `authenticated` y
grupos incluidos) no crea contexto alguno.

En remoto, el plazo se impone en el adaptador (temporizador), todo
fallo de transporte se mapea a `Indeterminate` tipado
(plazo, no disponible, sin credencial, valor desconocido) y no
existe fallback a política antigua ni a evaluación local.

## Mutaciones reintentables y auditoría durable

`MutationLedger` da a cada mutación reintentable una sola ejecución
por clave de idempotencia (ligada a cuenta y huella del contenido) en
una revisión esperada: un reintento tras timeout devuelve el
resultado almacenado en memoria de proceso (persistencia real
pendiente del adaptador del almacén propietario, ver abajo) sin
duplicar el grant; la misma clave
con otro contenido o una revisión esperada distinta se rechaza sin
efectos. El registro de auditoría exigible se añade en el mismo paso
atómico que la mutación en el almacén propietario: ambos existen o
ninguno existe (si la mutación falla, no hay ni resultado ni
auditoría). La persistencia física de este ledger tras reinicio
corresponde al adaptador del almacén propietario (Dgraph) y queda
fuera de esta entrega; el contrato y la atomicidad lógica están
probados.

## Operación por perfil: instalación, upgrade, reversión y recuperación

Una sola operación controla la migración de datos de cada perfil: el
preflight de instalación del chart (hooks `pre-install/pre-upgrade`
que verifican los SecretRefs declarados antes de crear el
Deployment) y, para los datos, la migración versionada del
almacén propietario ejecutada una sola vez por el Job/comando
declarado en su runbook. El preflight de Secrets no es una migración
de datos.

### Perfil embebido (soportado)

1. **Instalación**: crear los SecretRefs declarados (JWT/JWKS,
   credenciales Dgraph, identidad de transporte si aplica al resto
   de superficies), el ConfigMap CA y el bundle Cedar
   (`authorizationBundle` o volumen propio). `helm install` con el
   perfil elegido; las probes separadas (startup/liveness/readiness)
   gobiernan la disponibilidad: startup espera la inicialización
   compatible, liveness solo el proceso, readiness la capacidad de
   atender el perfil.
2. **Upgrade**: cambio compatible de imagen/chart. El checksum del
   bundle en la plantilla rueda los pods cuando cambia el contenido
   publicado; la revisión efectiva anunciada debe corresponder a la
   publicada antes de declarar el cambio efectivo.
3. **Reversión**: `helm rollback` vuelve a la revisión anterior de
   chart/imagen, pero **conserva** las escrituras posteriores (permisos
   retirados incluidos): revertir no resucita un permiso retirado ni
   reactiva políticas antiguas como autoridad. Si el schema nuevo no
   admite el binario anterior, la reversión se bloquea y se repara
   hacia delante.
4. **Recuperación**: restaurar copia verificada del almacén
   propietario y reconciliar bajas, revocaciones y cambios de
   permisos posteriores al punto de restauración; una restauración
   antigua no reactiva concesiones retiradas en silencio. La
   reapertura verifica autoridad y revisión efectiva.

### Perfil gRPC/HVP (NOT_RUN hasta cablear el transporte)

1. **Desbloqueo exacto**: clonar `hodei-verified-permissions` en el
   workspace (con autorización), levantar HVP, implementar
   `AuthorizationTransport` sobre su cliente gRPC (plazo, TLS,
   credencial de llamada) y ejecutar el mismo recorrido
   asignar → permitir → retirar → denegar contra el servicio real,
   más los fallos de transporte.
2. **Instalación**: declarar `mode: grpc` con endpoint, store,
   identidad (SecretRef) y CA (fixtures `profile-grpc.yaml`); el
   bundle local queda prohibido en este modo. Hasta el paso 1, el
   pod arranca la puerta de perfil y se niega a servir: es el
   comportamiento correcto, no un defecto a ocultar.
3. **Upgrade/reversión/recuperación**: las mismas reglas que en
   embebido, sobre los stores del servicio central; cambiar de
   embebido a gRPC transfiere la autoridad de escritura de forma
   explícita (primero comparación sin efectos, después transferencia
   del escritor), nunca con un simple cambio de flag ni doble
   escritura permanente. La disponibilidad de HVP es dependencia de
   las decisiones remotas: su caída bloquea como `Indeterminate`
   (visible), jamás como permiso por defecto.

## Evidencia de esta entrega

- Recorrido embebido sobre el evaluador Cedar real con la caché e
  invalidación ordenada del test (camino probado en test; en
  producción el bootstrap envuelve `SharedAuthorizer` directo y la
  retirada se propaga por recarga/rollout del bundle); mismo
  contrato embebido/remoto-simulado con iguales entradas y tiempo;
  fallo de transporte y timeout ⇒ `Indeterminate` bloqueante sin
  fallback.
- Tests negativos: permiso de otro recurso/generación/acción/
  cuenta/revisión no sirve al actuar; atributos inyectados por el
  llamante no se aceptan; llamante ausente o ajeno bloquea.
- Arranque: `validate_for_startup` de `hodei-authz` cableado en el
  binario de Artifacts (perfil sin capacidad compilada no arranca).
  Esto cierra el AC#6 abierto de HSP-567 (adopción en
  runtime/values con las mismas invariantes).
- Chart: `helm lint` y `helm template` por perfil (embebido válido;
  grpc incompleto rechazado; snapshot rechazado; campos remotos en
  embebido rechazados) con probes presentes en el render.
- NOT_RUN justificados: ejecución contra HVP real y despliegue en
  clúster/lab (instalación, upgrade y restauración representativos),
  con el paso de desbloqueo exacto arriba.
