# Snapshots duraderos del proxy RPM/Yum (HSP-235, AC2 y AC3)

Un repositorio `rpm` en modo `proxy` sirve el `repodata` del upstream **tal cual**, pero solo desde un
*snapshot* comprometido: una generación completa, verificada y duradera de `repomd.xml`,
`repomd.xml.asc` y de todo el metadata que ese `repomd` declara. Este documento fija el modelo de
amenaza, el contrato y los límites. Sigue el patrón de [`mirror-metadata.md`](mirror-metadata.md)
(ledger anti-rollback del proxy apt) y reutiliza su verificación OpenPGP (`src/openpgp.rs`), pero con
contrato propio: la monotonía no es una `Date` sino la `<revision>` que el propio `repomd` firmado declara.

## Modelo de amenaza

| Amenaza | Defensa | Código |
| --- | --- | --- |
| Replay de un `repomd` antiguo pero bien firmado (rollback) | La `revision` firmada más alta aceptada se persiste en Dgraph por (cuenta, repositorio, `upstream.id`). Una menor se rechaza | `E_RPM_ROLLBACK` |
| Upstream (o intermediario con la clave) que firma dos `repomd` distintos con la misma `revision` | Misma `revision` con digest de `repomd` distinto se rechaza | `E_RPM_EQUIVOCATION` |
| `repomd` o firma sustituidos, o firmados con otra clave | Verificación OpenPGP del `repomd` contra `upstream.gpg_key_armor` (clave anclada por el operador, nunca una que anuncie el upstream). Sin clave configurada, rechazo | `E_RPM_SIGNATURE` |
| `repomd` sin `<revision>` decimal u64 única y en texto plano | Falla cerrado: no se puede establecer monotonía | `E_RPM_NO_REVISION` |
| Descarga parcial / mezcla de generaciones (repomd nuevo + primary viejo o truncado) | Se bajan a *staging* (CAS, sin mapping de ruta) todos los ficheros declarados; cada uno se compara con el checksum que declara el `repomd` firmado; solo si todos cumplen, un único compare-and-swap mueve el puntero | `E_RPM_CHECKSUM`, `E_RPM_FETCH` |
| `repomd` firmado que declara ubicaciones fuera de `repodata/`, absolutas, con `..` o fuera de los `scopes` del upstream (SSRF / path traversal) | Se rechaza la generación completa antes de comprometer nada; el fetch pasa por el mismo `ProxyFetcher` (scopes, egress/SSRF, redirects, topes, timeouts) | `E_RPM_REPOMD`, `E_RPM_FETCH` |
| Carrera entre dos refrescos | Generaciones inmutables + puntero con `expected_generation` (upsert condicional atómico en Dgraph). Perder la carrera frente a la misma generación firmada es éxito; frente a otra es rechazo | `E_RPM_COMMIT` |
| Fallback directo al upstream cuando falla algo | No existe: `repomd`, firma y metadata solo salen del snapshot comprometido; metadata no declarada es `404` y no se pide al upstream | — |

Todas las negativas son `502` con el código estable en el cuerpo, se registran con `tracing::warn!` y se
auditan como `artifacts:VerifyMirrorMetadata` (`Denied`) con la correlación de la petición. Si el almacén
de snapshots no responde: `503` (falla cerrado). El snapshot previo **no se modifica nunca** ante un
rechazo.

## Contrato

- **Namespace:** `account | repository | upstream.id`, con escape de `|`, `%` y `@`; dos triples distintos
  nunca comparten clave. Una cuenta ajena ve `404` y no provoca ninguna petición al upstream.
- **Generación local** `u64` (1, 2, ...): inmutable, independiente de la `revision` del upstream. El puntero
  (`rpm_pointer`) apunta a una generación; las filas de generación nunca se reescriben.
- **Raíces de GC:** cada blob del snapshot (repomd, firma, primary y metadata declarado) es una raíz
  (`rpm_snapshot_root`) del GC por cuenta/repositorio, así que el barrido no borra lo que un snapshot
  comprometido referencia.
- **Orden de una renovación** (`GET repodata/repomd.xml` en línea): (1) *staging* de `repomd` y firma;
  (2) verificación de la firma; (3) juicio de la `revision` contra el snapshot comprometido (rollback y
  equivocación se rechazan **antes** de bajar nada más; la misma generación es idempotente y no baja nada);
  (4) compuerta de confianza (`trust::admit`); (5) *staging* y checksum de cada metadata declarado;
  (6) compare-and-swap del puntero.
- **Segunda descarga:** un segundo `GET repomd.xml` re-valida el `repomd` (2 peticiones pequeñas) pero no
  vuelve a bajar primary ni paquetes. El primary, el resto del metadata y los `.rpm` ya descargados salen del
  snapshot/CAS sin tocar la red.
- **Paquetes:** el `.rpm` se verifica contra el sha256 que el primary *comprometido* declara para su ruta;
  sin snapshot no hay verificación posible y no se sirve.
- **Offline** (`HODEI_PROXY__OFFLINE` o `cache.offline`): se sirve el snapshot comprometido con
  `x-hodei-cache: offline`, sin ninguna petición al upstream; sin snapshot, `503`.
- **Permisos:** `Artifacts::Action::"DownloadAsset"` se decide antes de cualquier acceso al upstream o al
  almacén. No se añade ninguna acción Cedar nueva: no hay superficie operativa nueva.

## Límites declarados

- **Acreditado con cliente real sobre fixture local (HSP-360):** el `dnf5` real de un contenedor Fedora
  instala un RPM real (construido con `rpmbuild` en el propio contenedor) a través del **proxy directo**,
  con `repo_gpgcheck=1` verificado contra la clave del upstream que el propio proxy sirve en `key.asc`,
  checksum del metadata según el `repomd` firmado y checksum del paquete según el primary comprometido.
  El mismo `dnf`, con caché de cliente vacía y upstream bloqueado, instala otra vez y todo sale del
  snapshot comprometido sin una sola petición al upstream; ante contenido del paquete manipulado,
  **falla cerrado** y no instala nada. **Límite de la acreditación:** el upstream es un fixture local
  controlado y firmas OpenPGP reales; no se ha acreditado ningún upstream público real ni la familia
  Fedora completa (una sola versión del cliente `dnf5`).
- **Solo se verifica la firma del `repomd`** (`repo_gpgcheck`). La firma de cada `.rpm` (`gpgcheck`) la
  sigue verificando el cliente, con la clave que sirve `key.asc`.
- **Sin re-baseline de operador:** a diferencia de apt (`ManageMirrorMetadata`), no hay superficie para
  aceptar un retroceso legítimo del upstream (mirror restaurado). La vía actual es cambiar `upstream.id`
  en la configuración del repositorio, que abre un linaje nuevo (y deja el anterior intacto y auditable).
- **Sin ventana de frescura:** no hay `Valid-Until` en `repomd`; un upstream congelado con firma válida se
  sigue sirviendo. Solo se detecta retroceso o fork, no congelación.
- **Disponibilidad en línea:** con el upstream caído o con un rechazo, `repomd.xml` responde `502`; el
  primary y los paquetes ya comprometidos siguen saliendo del snapshot. Para servir el snapshot sin
  renovar, use el modo offline.
- **Una sola generación servible:** tras avanzar, el metadata de la generación anterior deja de ser servible
  (un cliente con un `repomd` viejo recibe `404` de sus ficheros). Las filas anteriores se conservan, pero
  el reparto concurrente de dos generaciones no está resuelto.
- **Blobs en *staging*:** una generación rechazada puede dejar blobs en el CAS sin raíz; no se sirven y el GC
  los trata como cualquier blob huérfano.
- **Sin auditoría de éxito** de la renovación (solo de rechazos) y sin recibo de procedencia para el
  metadata en *staging*.
- **Tamaño:** como mucho 512 ficheros de metadata declarados y 900 kB de carga útil por snapshot.

## Pruebas

`tests/hsp235_rpm_proxy.rs` (router y binario reales, Dgraph real, upstream local mutable, OpenPGP real):
rollback tras reinicio, equivocación, descarga parcial, firma inválida/manipulada (sin snapshot y con
snapshot previo), metadata declarado fuera de scope, segunda descarga y offline sin red, caída del upstream,
aislamiento por repositorio y cuenta, denegación Cedar antes del fetch y compuerta de confianza. Con el
**cliente real `dnf5`** de un contenedor Fedora (HSP-360): instalación de un RPM real por el proxy directo
con `repo_gpgcheck=1`, reinstalación con caché de cliente vacía y upstream bloqueado servida desde el
snapshot, y rechazo cerrado de contenido de paquete manipulado sin instalar nada. El registro de la
ejecución (`target/uat/hsp235-rpm-proxy.json`) deja comando, versión del cliente, SHA, estado y endpoint
de cada caso; sin cliente disponible los casos quedan `NOT_RUN`, nunca verdes.
Unitarias: `judge_revision` (`src/handlers/yum.rs`), `repomd_revision`, `decode_primary` y checksum de
paquete (`hodei-catalog::yum`), y ida y vuelta/colisión de namespaces (`hodei-catalog-storage`).
