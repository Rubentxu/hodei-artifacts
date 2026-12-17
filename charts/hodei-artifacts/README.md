# Chart de Helm de hodei-artifacts

Despliega `hodei-artifacts-api` en Kubernetes sobre el **perfil de grafo**
(`RUN_MODE=dgraph`, HSP-314 F2): un Alpha de Dgraph es la autoridad única de los
metadatos y los bytes viven en S3. Las variables siguen
[`config/dgraph.toml`](../../config/dgraph.toml),
[`src/config.rs`](../../src/config.rs) y
[`docs/community/configuration.md`](../../docs/community/configuration.md).
Si algo de aquí discrepa del código, manda el código.

**Para instalar en un clúster de cliente, paso a paso y con un solo
fichero de valores, sigue
[Instalación en un cliente](#instalación-en-un-cliente)** (con su
apéndice para el laboratorio de un nodo, listo para DPL-04). El resto
de este documento describe el contrato de render del chart; la
sección nueva no lo sustituye: lo vuelve instalable. Desplegado en
vivo en el laboratorio de un nodo (DPL-04/HSP-493.4, con las
desviaciones del apéndice: Garage lean, host nip.io y clase del
nodo); en un clúster de cliente con el perfil balanced sigue sin
desplegarse, y allí el procedimiento está probado en render
(`scripts/test-helm-chart.sh`), no en un clúster real.

## Estado honesto

- Los perfiles `standalone` y `rocksdb-garage` **se retiraron**: la imagen ya no
  lleva el motor embebido (RocksDB), así que `helm template` falla con un
  mensaje que remite al perfil `graph`.
- El perfil `graph` (`values.yaml`, por defecto) renderiza una API sin estado
  (`replicaCount >= 1`, `RollingUpdate`, sin PVC) que
  llega al Alpha por `graph.endpoint` o, con `dgraph.enabled`, al Alpha del
  propio chart. La contraseña ACL de la cuenta de servicio se referencia desde
  un Secret (`graph.credentials.existingSecret`): el chart nunca la renderiza.
- **Sin probar en vivo en producción:** en un clúster de cliente
  (con el perfil balanced) el chart solo se ha renderizado
  (`scripts/test-helm-chart.sh`); no se ha desplegado allí. En el
  laboratorio de un nodo sí se desplegó en vivo (DPL-04/HSP-493.4,
  topología lean): instalación limpia, rotación de `groot`,
  upgrade, desinstalación con claims `Retain` y reinstalación con
  el testigo legible, todo verificado. Lo que además está probado
  con Dgraph y S3 reales es el binario y la imagen en perfil de
  grafo (`hsp237`, `hsp308`).
  El perfil Nano (HSP-407) está en el mismo caso: el render y sus fixtures
  inválidos están probados; **no se ha ejecutado** una instalación real con
  restart sobre un claim, ni se declara como instalada. La topología Lean
  de Garage (HSP-408) quedó ejercitada en vivo en ese laboratorio; la
  Balanced sigue sin despliegue en vivo, sin prometer HA operada.
- **Superficies cerradas hasta F3 (HSP-314):** la investigación, los hechos de
  riesgo y el reactor de CVE no tienen cableado sobre Dgraph y siguen cerrados
  en este perfil.

El servicio **no termina TLS** (`src/main.rs` sirve HTTP en claro). Termina TLS
en el Ingress o en el balanceador y define `config.publicBaseUrl` con
esquema `https`.

## Qué renderiza

- **API**: sin estado, sin PVC bajo las autoridades S3; su
  `PodDisruptionBudget` es opt-in (`pdb.enabled`, apagado por defecto;
  `values-production.yaml` lo activa con `maxUnavailable: 1`, DIST-05) y
  el del StatefulSet de Garage (`garage.pdb`, HSP-408) sigue guardando el
  quórum de escritura del almacén. El escalado horizontal (PDB + HPA
  opt-in) está en [«Escalado horizontal de la API»](#escalado-horizontal-de-la-api-pdb-y-hpa-dist-05hsp-540).
  La
  estrategia de rollout la decide el contrato de almacenamiento:
  `RollingUpdate` (con `maxUnavailable` 0 y `maxSurge` 1) para S3, `Recreate`
  bajo la autoridad filesystem (perfil Nano, HSP-407). Corre como no-root
  (UID/GID y `fsGroup` 10001, el de la imagen), con `readOnlyRootFilesystem`,
  sin capacidades y con `seccomp` `RuntimeDefault`. Las sondas son
  `/health/live` (arranque y vida) y `/health/ready` (disponibilidad, que
  depende del Alpha y de S3). El presupuesto por defecto incluye límite de
  CPU (`resources.limits.cpu: "1"`, HSP-493.2) y, con más de una réplica,
  una anti-afinidad de pod **preferida** entre nodos (nunca obligatoria:
  un clúster de un nodo sigue agendando); si declaras tu propia
  `podAntiAffinity` en `affinity`, el chart la respeta tal cual y no añade
  ninguna (precedencia documentada en `values.yaml`).
- **Dgraph** (opcional, `dgraph.enabled`): Zero/Alpha como StatefulSets con PVC
  `RWO` y ACL con el secreto HMAC de un Secret existente. Overlay:
  `values-graph.yaml`. Desde HSP-493.2 los claims se conservan por defecto
  (`Retain` en `dgraph.{alpha,zero}.persistence.retention`, la política
  `persistentVolumeClaimRetentionPolicy` de cada StatefulSet, igual que en
  Garage), Zero y Alpha declaran límites de CPU/memoria y sonda de vida
  (`/health` además de la readiness existente) y corren con
  `readOnlyRootFilesystem` (las escrituras declaradas van al PVC y a un
  `emptyDir` en `/tmp`, con el `--tmp` del Alpha declarado en la
  plantilla); ejercitado en vivo en el laboratorio de DPL-04.
- **NetworkPolicy** (opcional, `networkPolicy.enabled: false` por defecto,
  HSP-493.2): al activarla se renderiza una política `default-deny` por
  componente presente (API, Dgraph si está habilitado, Garage si está
  gestionado) con los allows mínimos del cableado real (puerto de la API,
  Alpha gRPC, Garage S3/admin, mallas internas y DNS). **Necesita un CNI
  que haga cumplir NetworkPolicy** (Calico, Cilium…); sin él, las políticas
  son inertes. Los extremos externos declarados abren solo su puerto
  declarado, y `networkPolicy.additional{Ingress,Egress}` es la vía para
  lo no derivable (p. ej. los endpoints por defecto de AWS). El
  perfil `values-production.yaml` la activa (HSP-533.2): sin un
  CNI que la haga cumplir, esas políticas son inertes.
- **Observabilidad** (opcional, HSP-493.2 / DIST-06): `service.annotations`
  se renderiza en el Service cuando se declara (por defecto, nada cambia),
  y con Prometheus Operator presente se pueden activar un `ServiceMonitor`
  y un `PrometheusRule` opt-in (`serviceMonitor.enabled` /
  `prometheusRule.enabled`, apagados por defecto y en
  `values-production.yaml`). El detalle está en la subsección
  «Observabilidad con Prometheus Operator» (DIST-06, HSP-541). El snapshot
  detallado sigue siendo el JSON administrativo de `/api/v1/metrics`
  (JWT Bearer más permiso Cedar, `Snapshot` en `src/handlers/metrics.rs`);
  el scrape de Prometheus usa la exposición de texto raíz `GET /metrics`,
  distinta y mínima a propósito.
- **Schema de values** (`values.schema.json`, HSP-493.2): `helm lint`,
  `template` e `install` validan tipos, rangos y enums de los values, con
  `additionalProperties: false` en el árbol que el chart posee: una errata
  (`ingress.enable`, `replicaCountt`), un puerto fuera de rango, un periodo
  de gracia negativo o un `pullPolicy` inválido fallan con diagnóstico en
  vez de renderizar en silencio. Lo semántico que exige varios values a la
  vez sigue fallando en las plantillas, con su motivo.
- **Garage** (opcional, `garage.enabled`): un StatefulSet con **dos
  `volumeClaimTemplates` RWO separados** por réplica (`meta`, pensado para SSD
  de baja latencia, y `data`, para capacidad), topología declarada
  (anti-afinidad, dispersión y PDB con más de una réplica, HSP-408) y un Job
  de arranque idempotente (layout, bucket e importación de clave desde un
  Secret mediante la API de administración v2 de Garage). Detalles en la
  sección siguiente.
- **ConfigMap `<release>-storage-binding`**: la proyección del contrato
  StorageBinding (HSP-404): proveedor, perfil, familia de backend declarada,
  capacidad, retención, redundancia y riesgo de doble replicación, modo de
  credenciales y dueño de cada rol. Solo referencias, nunca valores de secretos.

### Observabilidad con Prometheus Operator (DIST-06, HSP-541)

Dos interruptores opt-in, independientes y **apagados por defecto**
(también en `values-production.yaml`, que los declara apagados a
propósito):

- `serviceMonitor.enabled: true` renderiza un `ServiceMonitor`
  (`monitoring.coreos.com/v1`) que selecciona el Service de la API de
  esta release por sus etiquetas reales y hace scrape, cada 30 s, del
  puerto con nombre `http` en el path raíz `/metrics`.
- `prometheusRule.enabled: true` renderiza un `PrometheusRule` con el
  grupo `hodei-artifacts` y tres alertas sobre señales que esa
  exposición emite de verdad (ver abajo).

**Precondición innegociable:** los CRD de `monitoring.coreos.com/v1`
del Prometheus Operator deben existir en el clúster antes de activar
cualquiera de los dos. Sin el operador, la instalación falla al
aplicar porque el tipo no existe; por eso el perfil de producción los
deja apagados y este chart no instala el operador. Con ambos
interruptores apagados el render es byte-idéntico al base (la suite
del chart lo verifica comparando renders).

**Qué se scrapea.** `GET /metrics` en la raíz del Service responde en
formato de exposición de Prometheus (texto, versión 0.0.4;
`src/handlers/metrics.rs`, handler `prometheus`). No es el snapshot
administrativo: `/api/v1/metrics` sigue devolviendo el JSON detallado
tras JWT Bearer y permiso Cedar, y no se scrapea. La exposición raíz
es mínima a propósito, porque responde sin credencial —como las
sondas `/health` que la acompañan— y solo lleva lo seguro de leer en
el clúster:

- `hodei_build_info{service="hodei-artifacts-api",version="…"} 1`
  (gauge; la versión ya es pública en `/health`).
- `hodei_proxy_upstream_requests_total` y
  `hodei_proxy_upstream_errors_total` (contadores, **solo** si el
  plano proxy está configurado; si no, la serie no existe).
- `hodei_s3_read_route_integrity_failures_total` (contador, **solo**
  si el almacén de contenido es S3; si no, la serie no existe).

Una fuente no configurada no emite serie alguna: la ausencia nunca es
un cero fabricado. No hay contadores HTTP por estado en este proceso,
así que **no existe ninguna regla de ratio 5xx**: inventarla sería
alertar sobre una señal que el endpoint no expone.

**Qué alertas trae** (cada una con `severity`, `summary` y
`description` de qué la dispara; los matchers llevan el namespace y el
Service de esta release vía Helm):

- `HodeiTargetDown` (`critical`, 5m): `up == 0` para este
  target — Prometheus no consigue scrapear `/metrics` o la respuesta
  no se puede parsear.
- `HodeiS3IntegrityFailures` (`warning`, 1m):
  `increase(hodei_s3_read_route_integrity_failures_total[10m]) > 0`
  — la ruta de lectura S3 levantó veredictos de integridad sobre los
  bytes servidos.
- `HodeiProxyUpstreamErrorRatio` (`warning`, 10m): más del 10 % de
  las peticiones al upstream del proxy fallan en 5m
  (`hodei_proxy_upstream_errors_total` /
  `hodei_proxy_upstream_requests_total`, con denominador > 0). Solo
  puede disparar donde hay plano proxy configurado.

**Cómo apagarlas.** Basta volver a poner el interruptor en `false`
(por separado: se puede scrapear sin alertas, o tener las reglas sin
que este chart cree el target, si otro scrape config aporta las
mismas etiquetas `namespace`/`service`):

```bash
helm upgrade <release> <chart> \
  --set serviceMonitor.enabled=false \
  --set prometheusRule.enabled=false
```

La suite `scripts/test-helm-chart.sh` cubre ambos modos: apagado
byte-idéntico, y encendido con el selector, puerto y path del
`ServiceMonitor` contrastados contra el Service renderizado, las
expresiones limitadas a las series anteriores y kubeconform aceptando
el render (los kinds CRD se omiten por no tener schema en su registro
por defecto; la validación equivalente son esos asserts y los tests
Rust de la exposición).

## StorageBinding: el contrato declarativo de almacenamiento (HSP-404)

La sección `storageBinding` de `values.yaml` es la **única declaración de la
autoridad del contenido**: qué almacén guarda los bytes y bajo qué capacidad,
retención y redundancia declaradas. Las secciones `s3`, `garage` y `dgraph`
siguen siendo las dueñas del cableado de bajo nivel; el contrato valida su
coherencia y **falla al renderizar** (sin reserva local silenciosa) toda
combinación que no puede cumplir:

| Perfil de instalación | `provider` | Condición que impone |
| --- | --- | --- |
| `nano` | `filesystem` | PVC existente (BYO), `replicaCount` 1 (un solo escritor), rollout `Recreate` obligado (HSP-407) |
| `lean` | `garage` | `garage.replicationFactor` 1, capacidad igual a `garage.capacity` |
| `balanced` | `garage` | Redundancia declarada = `garage.replicationFactor`; la topología debe ofrecer lo que anuncia (HSP-408, sección siguiente) |
| `external` | `s3External` | `s3.bucket` y credenciales de una sola fuente (`secretRef` o identidad de workload) |

Se rechaza con el motivo en el mensaje: dos autoridades a la vez (Garage
instalado y `s3.endpoint` externo, o bajo `filesystem` cualquier resto de la
autoridad S3: bucket, endpoint, Secret de credenciales o CA),
`storageBinding.contentFamily` fuera de la matriz declarada de HSP-402
(`aws`, `garage`, `rustfs`, `seaweedfs`, `ceph`, `localstack`, `unknown` —la
misma que `[content.s3].profile` del producto—), retención negativa,
`storeReplicas` distinto de `garage.replicationFactor`, `lean` con
`garage.replicationFactor` mayor que 1, `casPath` vacía o relativa y familia
S3 compatible sin `endpoint`. Los campos de una autoridad ajena que queden
en los valores (un claim bajo `external`, p. ej.) no se proyectan: quedan a
cero en el ConfigMap.

## Perfiles Lean y Balanced: la topología de Garage (HSP-408/LST-10)

El chart declara dos topologías inequívocas para el Garage gestionado y
**falla el render** cuando la declaración anuncia algo que la topología no
ofrece (la pregunta falsable de la ficha):

- **Lean** (fixture `fixtures/profile-lean.yaml`): una instancia,
  `replicationFactor` 1, sin anti-afinidad, sin dispersión y sin PDB — el
  render **no anuncia HA** y no la ofrece. Declarar más réplicas bajo lean
  **falla el render**: el perfil ligero es exactamente una instancia.
- **Balanced** (fixture `fixtures/profile-balanced.yaml`): tres réplicas en
  failure domains distintos con `replicationFactor` 3, un nivel de
  replicación deliberado. Con más de una réplica el chart renderiza una
  anti-afinidad de pod **obligatoria** sobre `kubernetes.io/hostname` (fallar
  en el scheduling, nunca colocarse en el mismo nodo en silencio), una
  restricción de dispersión (`maxSkew` 1, `DoNotSchedule`) y el
  **`PodDisruptionBudget` de Garage** con `minAvailable` en el quóum de
  escritura (`rf/2 + 1`; 2 con rf 3, sobreponible con
  `garage.pdb.minAvailable`, pero nunca por debajo del quóum: una
  declaración inferior **falla el render**). Bajo `balanced`, desactivar la
  anti-afinidad, la dispersión, el PDB o declarar `replicationFactor` menor
  que 2 **falla el render** con el motivo (fixture
  `fixtures/rojo-balanced-no-topology.yaml`,
  que en la base renderizaba sin topología alguna).

Las dos topologías comparten el resto del contrato: dos PVC por réplica con
`storageClass` y retención declaradas por rol
(`garage.persistence.{meta,data}.retention: Retain|Delete`; Kubernetes aplica
una sola política por StatefulSet, así que los roles deben coincidir o el
render falla), límites de CPU/memoria explícitos (presupuesto separado del de
la API) y la configuración de motor versionada de la sección siguiente. La
proyección `garageTopology` del ConfigMap `<release>-storage-binding` y las
NOTES anuncian la topología realmente renderizada. **El alcance de la
redundancia es el almacén de objetos**: el Alpha de Dgraph sigue siendo una
única réplica, así que ningún render de este chart anuncia alta
disponibilidad de todo el producto.

### Configuración de motor versionada (`garage.config`)

El ConfigMap `garage.toml` (y su espejo Compose
[`deploy/garage/garage.toml`](../../deploy/garage/garage.toml)) renderiza la
base de durabilidad declarada:

| Parámetro | Valor | Contrato |
| --- | --- | --- |
| `db_engine` | `lmdb` | Motor de metadatos; define el formato en disco: **no se cambia** sobre volúmenes con datos |
| `metadata_fsync` | `true` | El valor por defecto upstream es `false`: aquí es explícito y declarar `false` **falla el render** |
| `data_fsync` | `true` | Igual que arriba; sin `fsync=false` para adornar benchmarks |
| `block_size` | `1048576` (1 MiB) | Solo afecta a subidas **nuevas**; no se cambia sobre volúmenes con datos |
| `compression_level` | `1` | zstd ligero; `none` es opt-in documentado |
| `lmdb_map_size` | `1TiB` | Reserva el espacio donde trabajan los snapshots (disco mapeado, no RAM) |
| `block_ram_buffer_max` | `256MiB` | Techo de bloques en RAM, **no** es el RSS máximo del proceso |
| `metadata_auto_snapshot_interval` | `6h` | Snapshot LMDB; guarda los dos más recientes y necesita espacio para ~4x la base de metadatos en el volumen `meta` |

Nada de esto **promete ausencia de pérdida ante desastre**: las copias de
seguridad siguen siendo tu red de seguridad. El opt-in para ficheros grandes
sobre red rápida (`block_size: 10MiB`, `compression_level: none`) está
documentado en
[`docs/community/operations.md`](../../docs/community/operations.md) y nunca
se aplica automáticamente a un volumen existente.

La familia declarada llega a la API como `HODEI_CONTENT__S3__PROFILE`; sin
declarar queda ausente, que es el camino conservador del producto. La
proyección completa del contrato (sin ningún valor de secreto, solo
referencias por nombre) queda en el ConfigMap
`<release>-storage-binding`: proveedor, familia, capacidad, retención,
redundancia, riesgo de doble replicación, dueño de cada rol de volumen y
capacidades esperadas; un doctor de instalación futuro podrá consumirlo.
Con `credentialMode: workloadIdentity` el chart no renderiza credenciales:
la cadena del SDK (IRSA / Pod Identity) las aporta; si el Secret de S3 y
workloadIdentity se declaran a la vez, el render falla.

Los fixtures de los cuatro perfiles y de las combinaciones inválidas viven
en `fixtures/` (excluidos del paquete por `.helmignore`).

## Perfil Nano: filesystem persistente con un único escritor (HSP-407)

El perfil `nano` (`storageBinding.provider: filesystem`) declara el CAS sobre
un PVC **existente** que tú aportas (BYO): el chart no crea claims y no crea
ninguna PVC de CAS. El contrato de la ficha se aplica así:

- **Un solo escritor, también en el rollout.** El `Deployment` renderiza
  `strategy.type: Recreate`: el pod viejo termina por completo antes de que
  arranque el nuevo, así que una actualización **no puede** abrir dos
  escritores sobre el mismo claim (la pregunta falsable de la ficha, cerrada
  en el render). El precio es una interrupción breve de servicio en cada
  upgrade; declarar `RollingUpdate` bajo este proveedor **falla el render**
  con el motivo (fixture
  `fixtures/invalid-filesystem-strategy-override.yaml`). Activar el HPA
  (`autoscaling.enabled: true`) bajo este proveedor **falla el render**
  (DIST-05): escalar abriría un segundo escritor sobre el mismo CAS.
  `replicaCount` mayor que 1 ya falla desde el contrato de HSP-404.
- **Fencing: RWOP cuando el CSI lo permita, RWO exige exclusividad
  demostrable.** El modo de acceso lo declara tu claim (el chart no lo
  crea). `ReadWriteOnce` (RWO) **no garantiza** exclusividad de escritor:
  solo fija el volumen a un nodo. Preferido: `ReadWriteOncePod` (RWOP),
  cuando el driver CSI lo soporta, que sí excluye a nivel de pod. Con RWO la
  exclusividad es política operativa: una réplica y, en un failover, el pod
  viejo debe terminar del todo antes de montar el claim en otro nodo.
  Failover y upgrade son **manuales**: no hay ningún mecanismo que mueva el
  escritor solo.
- **Retención del CAS.** El claim es tuyo: `helm uninstall` no lo borra y el
  CAS **sobrevive a la desinstalación**. El destino de los bytes al soltar el
  release lo decide la `reclaimPolicy` del PV subjacente: `Retain` conserva,
  `Delete` los pierde junto con el claim. La anotación
  `helm.sh/resource-policy: keep` no aplica aquí (es para recursos que el
  chart crea y este chart no crea la PVC del CAS).
- **CAS y staging en el mismo filesystem.** El producto deriva el staging de
  las subidas dentro del propio CAS (`<content.cas_path>/staging`,
  `crates/hodei-hub/src/blob.rs`), de modo que publicar termina en un
  renombrado atómico dentro del mismo volumen; el chart renderiza
  `HODEI_CONTENT__CAS_PATH` para ello. No separamos CAS y staging de
  subidas en montajes distintos: un staging fuera del CAS rompería el
  renombrado atómico. El **spool de la lectura verificada** (HSP-422,
  LSR-01) sí es un montaje distinto y propio: `verifiedSpool.path` sobre
  un `emptyDir` con `sizeLimit`, en los cuatro perfiles, con la cuota
  finita `verifiedSpool.maxBytes`; nunca comparte claim ni presupuesto
  con el CAS.
- **Sin promesa de HA.** Una réplica API, un escritor, `Recreate`: el
  almacenamiento local del perfil Nano no es alta disponibilidad ni tolera
  el fallo de un nodo. El contrato operativo completo está en
  [`docs/community/operations.md`](../../docs/community/operations.md)
  (sección 7).

## Escalado horizontal de la API: PDB y HPA (DIST-05/HSP-540)

La API escala horizontalmente **bajo las autoridades S3** (Garage
gestionado o S3 externo), verificado contra el código antes de declarar
nada: los metadatos y la cuota durable de bytes almacenados viven en
Dgraph (autoridad compartida, arbitrada por el servidor:
`src/quota_dgraph.rs`, cableada en `src/bootstrap.rs`), los bytes viven
en S3, y las sesiones de subida OCI por chunks se reanudan en cualquier
réplica desde el journal durable de Dgraph (`src/profile.rs`,
`src/oci/session_journal.rs`). No hay estado propio del proceso que una
segunda réplica rompa; lo que sí queda **por pod** es shaping y caché
recomputable, y conviene conocerlo antes de escalar:

| Por pod (se multiplica o se rehace por réplica) | Qué significa al escalar |
| --- | --- |
| Shaping de concurrencia de la cuota y presupuestos de subida en memoria (`src/quota.rs`, `src/upload_budget.rs`) | El límite efectivo es el declarado × nº de réplicas: es limitación de forma por proceso, declarada así en el código, no un libro de cuentas |
| Caché JWKS de trusted publishers (TTL 300 s, single-flight) y su conjunto anti-replay, más el token bucket (`src/publishers/mod.rs`) | Cada pod vuelve a obtener las claves por su cuenta (fail-closed si no las consigue); un `jti` replayado a otro pod no se detecta ahí —el token sigue sujeto a firma y expiración— y la tasa global declarada se multiplica por réplicas |
| Caché de decisiones de autorización (`src/authorization.rs`) | Un miss recalcula Cedar en el pod; con el bundle montado igual en todos, el resultado es el mismo |
| Hot cache de contenido (`contentHotCache`, `emptyDir`) y spool de lectura verificada | Un pod nuevo arranca frío y el spool muere con su pod: nunca son autoridad; perderlos es releer de S3, no perder contenido |
| Métricas (`/api/v1/metrics`) | Son lecturas locales del proceso (`src/handlers/metrics.rs`): agregarlas entre pods es trabajo del observador, no del chart |

- **PDB de la API** (`pdb.enabled` / `pdb.maxUnavailable`, el mismo
  patrón que `garage.pdb`): apagado por defecto —el render por defecto
  no cambia— y **activo en `values-production.yaml` con
  `maxUnavailable: 1`**: con las 2 réplicas de producción, un drenaje de
  nodo o un despliegue voluntario sacan un pod y el otro sigue
  sirviendo; el presupuesto nunca bloquea el drenaje. No se renderiza
  con `replicaCount: 1` sin HPA (nada que proteger, como el PDB de
  Garage con una réplica): el único pod drena libre en mantenimiento.
  `maxUnavailable: 0` falla el render: colgaría cada drenaje.
- **HPA opt-in** (`autoscaling.enabled`, `minReplicas`, `maxReplicas`,
  `targetCPUUtilizationPercentage`): apagado por defecto y con el
  render byte-idéntico. Encendido renderiza un
  `HorizontalPodAutoscaler` (`autoscaling/v2`, CPU) sobre el Deployment
  de la API y **manda sobre el número de réplicas**: el Deployment no
  renderiza `replicas` y `replicaCount` se ignora (manda
  `minReplicas`). Necesita un **metrics-server** en el clúster: sin él
  el objeto se crea pero la CPU queda `<unknown>` y no se escala nada;
  no es un error de instalación, es un HPA inerte.

**Cuándo NO activar el HPA:**

- Bajo el proveedor `filesystem` (perfil Nano, un solo escritor):
  activar `autoscaling.enabled` **falla el render** con el remedio;
  escalar pondría dos escritores sobre el mismo CAS.
- Sin metrics-server: no escala, solo añade un objeto que miente en
  `kubectl get hpa` si nadie mira el estado.
- Esperando «HA del producto»: el Alpha de Dgraph sigue siendo una
  réplica y Garage tiene su propio PDB de quórum; el HPA escala la API,
  no anuncia disponibilidad completa del sistema.

## Secretos

El chart **nunca renderiza un `Secret`**: solo referencia Secrets existentes.

```bash
kubectl create secret generic hodei-s3 \
  --from-literal=access-key-id="<GK...>" \
  --from-literal=secret-access-key="<secret>" \
  --from-literal=rpc-secret="$(openssl rand -hex 32)" \
  --from-literal=admin-token="$(openssl rand -base64 32)"
kubectl create secret generic hodei-dgraph-acl \
  --from-literal=hmac-secret="$(openssl rand -hex 32)"   # solo con dgraph.enabled
kubectl create secret generic hodei-dgraph-credentials \
  --from-literal=password="<contraseña ACL de la cuenta de servicio>"
```

El identificador de clave de Garage debe cumplir su formato (`GK` más 24
caracteres hexadecimales). Las credenciales de S3 llegan a la API como
`AWS_ACCESS_KEY_ID` y `AWS_SECRET_ACCESS_KEY` (cadena estándar del SDK).
`secrets.existingSecret` aporta, opcionalmente, `HODEI_METADATA_SIGNER_ARMOR`
y —solo con el bundle de autenticación declarado— `HODEI_SECURITY__AUTH_JWT_SECRET`
junto a `HODEI_SECURITY__AUTH_ISSUER`, `HODEI_SECURITY__AUTH_AUDIENCE`,
`HODEI_SECURITY__AUTHORIZATION_POLICY_PATH` y
`HODEI_SECURITY__AUTHORIZATION_SCHEMA_PATH` (values `security.*`, los
cuatro o ninguno; una declaración parcial falla el render). El secreto
JWT suelto, sin el bundle, hacía rechazar el arranque al validador de
configuración del producto — ningún pod arrancaba —, así que la
plantilla solo lo renderiza dentro de un bundle completo (verificado
en vivo en DPL-04). Los ficheros de política y esquema en las rutas
declaradas llegan por una de dos vías: los monta el operador con
`extraVolumes`/`extraVolumeMounts` desde su propio ConfigMap/Secret,
o los renderiza y monta el chart desde
`security.authorizationBundle` (HSP-533.1, siguiente apartado). En
ambos casos el contenido lo declara el operador; el chart no trae
política por defecto.

El secreto de credencial de los **trusted publishers** (OIDC,
HSP-534) se declara igual de por referencia, con su propio knob:
`security.publisherCredentialSecret.existingSecret` nombra el
Secret existente del operador y `.key` su clave (por defecto
`publisher-credential-secret`, de al menos 32 bytes). Declarado,
el chart renderiza `HODEI_SECURITY__PUBLISHER_CREDENTIAL_SECRET`
desde ese Secret y el producto monta el intercambio OIDC, que
gobierna el permiso Cedar `ManageTrustedPublishers`. Dos
condiciones que el operador debe conocer antes de declararlo:
los JWKS de los emisores se obtienen por el egress configurado
(`HODEI_PROXY__ALLOWED_HOSTS`); el perfil de grafo siempre
construye el proxy plane, así que sin egress declarado la
obtención falla cerrada en tiempo de petición, no en el
arranque. Y sin declararlo no se
renderiza nada: el handler responde `501` («trusted publishers
are not configured») y la superficie queda inerte. Es un secreto
distinto del JWT de usuario a propósito: un token de usuario
nunca vale como credencial de publisher. El perfil de producción
lo declara cerrado (`existingSecret: ""`).

```bash
kubectl create secret generic hodei-runtime \
  --from-literal=publisher-credential-secret="$(openssl rand -hex 32)"
```

```yaml
security:
  publisherCredentialSecret:
    existingSecret: hodei-runtime   # clave publisher-credential-secret
```

La consecuencia práctica (HSP-516): con `console.enabled` (el valor
por defecto) y **sin** el bundle declarado, la instalación arranca
sana, la consola se sirve y **nadie puede iniciar sesión** —ningún
token es aceptable, todo responde `401` y no hay camino de primer
dato—. El chart lo avisa en la nota de Helm al instalar
(`WARNING (console without the security bundle…)`) y la verificación
tras la instalación lo da por no listo, con el remedio exacto. Un
perfil que prefiera el error duro declara además
`security.requireBundleForConsole: true`: el render falla con el
remedio en el mensaje. El valor por defecto es `false` para no
romper los perfiles actuales sin consola o con la superficie
administrativa cerrada, que siguen renderizando igual que antes.

### Bundle Cedar gestionado por el chart y superficie administrativa (HSP-533.1)

Además de montar tu propio ConfigMap/Secret con
`extraVolumes`/`extraVolumeMounts` (la vía que ya existía y no
cambia), el chart puede **renderizar y montar el bundle Cedar**
desde el contenido que declaras en tus valores:

```yaml
security:
  adminApiEnabled: true          # interruptor de la superficie administrativa
  authIssuer: "https://issuer.example"
  authAudience: "hodei-artifacts"
  authorizationBundle:
    enabled: true
    policiesCedar: |-
      permit(principal == Iam::User::"hrn:hodei:iam::acme:User/operator", action == Admin::Action::"AccessAdminApi", resource);
      permit(principal == Iam::User::"hrn:hodei:iam::acme:User/operator", action == Artifacts::Action::"CreateRepository", resource);
      permit(principal == Iam::User::"hrn:hodei:iam::acme:User/operator", action == Artifacts::Action::"ManageRepositoryConfiguration", resource);
    schemaJson: |-
      { … contenido literal completo de config/examples/schema.json … }
secrets:
  existingSecret: hodei-runtime   # clave auth-jwt-secret
```

- Con `enabled: true` el chart renderiza el ConfigMap
  `<release>-cedar` (claves `policies.cedar` y `schema.json`, con
  owner de Helm) y monta cada fichero en su ruta efectiva:
  `authorizationPolicyPath`/`authorizationSchemaPath` si los
  declaras, o `/etc/hodei/policies.cedar` y `/etc/hodei/schema.json`
  en caso contrario; esas mismas rutas son las que se renderizan
  en `HODEI_SECURITY__AUTHORIZATION_POLICY_PATH` y
  `HODEI_SECURITY__AUTHORIZATION_SCHEMA_PATH`. No necesitas
  `extraVolumes` para el bundle. Si pegar el contenido en values
  te resulta incómodo, puedes pasarlo al instalar con
  `--set-file security.authorizationBundle.policiesCedar=<tu fichero>`
  y `--set-file security.authorizationBundle.schemaJson=<tu fichero>`;
  el contenido sigue siendo el tuyo, nunca uno del chart.
- `enabled: true` sin ambos contenidos, o contenido con
  `enabled: false`, falla el render con el remedio en el mensaje.
  El bundle de producción sigue exigiendo el conjunto completo:
  `authIssuer`, `authAudience` y `secrets.existingSecret`.
- El esquema que declares debe cubrir **todas** las acciones que
  el servicio autoriza (`src/actions.rs`): si falta alguna, el
  servicio no arranca. `config/examples/schema.json` declara las
  26 acciones `Artifacts` y también el namespace `Admin` con
  `AccessAdminApi` (las comprobaciones de arranque exigen además,
  cuando el cableado está presente, `ManageTrustedPublishers`,
  `VerifyTrustPassport` y `PromoteAsset`/`RevokePromotion`, todas
  incluidas), así que es la base correcta para `schemaJson`. El
  esquema de `config/community/` **no** declara el namespace
  `Admin`: con la superficie administrativa abierta, ese esquema
  no sirve.
- `security.adminApiEnabled: true` renderiza
  `HODEI_SECURITY__ADMIN_API_ENABLED=true`; con `false` (el valor
  por defecto) no se renderiza nada y gobierna el defecto de la
  imagen (`false`). El interruptor por sí solo no concede nada:
  la puerta administrativa exige además autenticador/autorizador
  configurados (el bundle completo) y un permit Cedar de
  `Admin::AccessAdminApi` para el principal llamante en cada ruta.
- **Cómo se siembra el primer principal.** No hay endpoint de
  login ni usuario en base de datos: el principal es la entidad
  Cedar `Iam::User` cuyo identificador coincide con el `sub` del
  token (`hrn:hodei:iam::<account>:User/<usuario>`) y con su claim
  `account`. Sembrar el primer operador es, en orden: crear el
  Secret con el secreto JWT, darle a ese principal los permits
  necesarios en `policiesCedar` (empieza por `AccessAdminApi` y
  las acciones de gestión que vayas a ejercer, y amplía con
  criterio de mínimo privilegio desde `src/actions.rs`;
  `config/examples/policies.cedar` es una plantilla de ejemplo
  con otro principal), y acuñar tokens con ese `sub`/`account` y
  el `iss`/`aud` declarados. El ejemplo mínimo de arriba deja a
  `operator` listo para abrir la superficie administrativa y
  crear/configurar el primer repositorio.

## TLS hacia Dgraph

`graph.endpoint` es `host:puerto` sin esquema. Con `graph.tls.enabled: true`
(el valor predeterminado), el cliente valida el certificado del Alpha con una
CA PEM suministrada por el operador en un ConfigMap existente. Crea el
ConfigMap en el mismo namespace, con la clave `ca.crt`, y declara su nombre en
`graph.tls.caConfigMap`; el chart no crea ni contiene el certificado.

```bash
kubectl create configmap hodei-dgraph-ca --from-file=ca.crt=/ruta/a/ca.pem
```

La clave se proyecta en `graph.tls.caCertPath` (por defecto
`/etc/hodei/dgraph/ca.crt`) mediante un volumen de solo lectura disponible
antes de arrancar la API. Con TLS activo, la ruta debe apuntar a un archivo
directamente dentro del directorio reservado `/etc/hodei/dgraph`; se puede
cambiar el nombre del archivo, cuyo primer carácter debe ser alfanumérico,
`_` o `-`. El volumen cubre todo ese directorio. Se rechazan rutas fuera de
él para no ocultar el ejecutable, la configuración u otros archivos de la
imagen. Las instalaciones que usaban otra ruta deben actualizarla. En una
imagen personalizada, el operador debe reservar ese directorio sin archivos
necesarios: el chart no puede inspeccionar su contenido. Con TLS activo,
el render rechaza cualquier solapamiento de ese directorio con los demás
montajes de la API, incluidos `extraVolumeMounts`, tanto si coinciden como si
uno contiene al otro. El ConfigMap y su clave deben existir: de lo contrario
Kubernetes no arrancará el contenedor.
El render rechaza una referencia o ruta ausente. `graph.tls.serverName` debe
coincidir con la identidad del certificado; configúralo para tu Alpha.
Cambiar el contenido de la CA requiere reiniciar los pods para que el cliente
vuelva a leerlo. El overlay `values-graph.yaml` desactiva TLS para su Alpha
interno en texto claro y no monta CA; úsalo solo en una red confiable. El
chart no configura TLS en ese Alpha ni configura identidad de cliente mTLS.

El cliente abre la CA declarada al iniciar cada conexión al Alpha, y el
arranque se detiene con un diagnóstico que nombra el archivo cuando el
material no sirve: si la ruta no existe, el error dice `the TLS material at
'<ruta>' could not be read`; si el archivo existe pero no es un PEM con
certificado, dice que no es PEM válido. Con TLS desactivado la CA no se lee:
su ausencia no detiene el arranque.

## Uso

```bash
# Alpha propio (TLS declarado) y S3 propio
helm install hodei charts/hodei-artifacts \
  --set graph.endpoint=alpha.example.com:9080 \
  --set graph.credentials.existingSecret=hodei-dgraph-credentials \
  --set graph.tls.caConfigMap=hodei-dgraph-ca \
  --set graph.tls.serverName=alpha.example.com \
  --set s3.existingSecret=hodei-s3 --set s3.endpoint=s3.example.com
# Dgraph dentro del clúster
helm install hodei charts/hodei-artifacts -f charts/hodei-artifacts/values-graph.yaml
# S3 externo declarado como contrato (perfil external, familia aws)
helm install hodei charts/hodei-artifacts -f charts/hodei-artifacts/fixtures/profile-external.yaml
# Garage gestionado ligero (perfil lean, un solo factor de replicación)
helm install hodei charts/hodei-artifacts -f charts/hodei-artifacts/fixtures/profile-lean.yaml
# Garage gestionado redundante (perfil balanced: 3 réplicas, rf 3, topología y PDB)
helm install hodei charts/hodei-artifacts -f charts/hodei-artifacts/fixtures/profile-balanced.yaml
SOURCE_DATE_EPOCH=1700000000 helm package charts/hodei-artifacts            # reproducible
# Sin checkout: el chart publicado se instala por referencia OCI (HSP-537)
helm install hodei oci://ghcr.io/rubentxu/charts/hodei-artifacts --version 0.7.0
helm install hodei oci://ghcr.io/rubentxu/charts/hodei-artifacts@sha256:<digest-del-recibo>
```

### La imagen que instala este chart

El chart no lleva la imagen dentro: la declara, y el operador decide de donde
la saca. La release publica la imagen de la API en el registro de GitHub
Packages, con la version de la API (el `appVersion` del chart) como etiqueta,
y ese es el valor por defecto del chart: `image.repository` es
`ghcr.io/rubentxu/hodei-artifacts-api` y, con `image.tag` vacio, la etiqueta
es el `appVersion` (0.7.0).

```bash
helm install hodei charts/hodei-artifacts \
  --set image.digest=sha256:<digest> \
  --set graph.endpoint=alpha.example.com:9080
```

El **digest** es la fijacion que se recomienda en produccion: la etiqueta
sola puede volver a apuntar a bytes distintos. El digest que declara la
imagen en el registro es el campo `oci.archive_manifest_digest` del manifiesto
de la release (`<binario>-<version>-<arquitectura>.manifest.json`): es el
manifest que lleva dentro el archivo OCI, y es el que el registro reproduce
al recibirlo. El campo `oci.digest` del mismo manifiesto es el digest de la
imagen local segun `podman inspect`, y **no** es el mismo: fijar la
instalacion con eluo haria fallar el `pull`. Con `image.tag` vacio el chart
usa `.Chart.AppVersion`, de modo que la version del chart y la de la API son
la misma mientras no se declaren aparte.

#### Cadena única de publicación: del bundle firmado al registro (HSP-536)

La imagen ya no se publica a mano fuera del bundle: un solo paso,
`scripts/publish-release.sh`, empuja la imagen y adjunta sus SBOM y su
provenance como attestations consultables por el digest publicado, y
`scripts/verify-release.sh --registry` falla si el digest del registro
no corresponde al manifest firmado de la misma release. El bundle local
y su verificación en directorio limpio se conservan tal cual.

```bash
# 1. Construir y firmar el bundle (o solo el OCI del host, con su ruta
#    por defecto o absoluta: scripts/package-oci.sh dist)
scripts/release-bundle.sh dist

# 2. Verificación local del bundle firmado
scripts/verify-release.sh --require-bundle dist

# 3. Credencial de GHCR: paso manual del operador, con un token con
#    permiso de escritura en el paquete. Ningún script la lee de dist/
#    ni la guarda; publish-release acepta --auth-file si el operador
#    quiere pasarle un fichero de credenciales ya creado.
podman login ghcr.io   # y, para oras: oras login ghcr.io

# 4. Publicar imagen + attestations en una sola operación
scripts/publish-release.sh \
  --registry ghcr.io/rubentxu/hodei-artifacts-api dist

# 5. Fijar en values-production.yaml el digest que imprime el paso
#    anterior (image.digest) y commitear ese cambio como paso de
#    release. El registro queda en dist/publication.json, sin firmar y
#    fuera de SHA256SUMS: la autoridad sigue siendo el manifest firmado.

# 6. Verificar el registro contra el manifest firmado
scripts/verify-release.sh --require-bundle \
  --registry ghcr.io/rubentxu/hodei-artifacts-api@sha256:<digest> dist
```

El mecanismo, y por qué no un `podman push` manual: la imagen se copia
con `skopeo copy --preserve-digests` desde el layout OCI del archivo del
bundle, de modo que el digest que guarda el registro es exactamente el
`oci.archive_manifest_digest` del manifest firmado (una copia normal
re-serializa el manifest y cambia su digest; el `oci.digest` de
`podman inspect` tampoco es el digest del registro). Sobre ese digest,
`oras attach` adjunta tres attestations con los bytes exactos de los
ficheros del bundle —SBOM SPDX
(`application/vnd.hodei.sbom.spdx+json`), SBOM CycloneDX
(`application/vnd.hodei.sbom.cyclonedx+json`) y provenance SLSA
(`application/vnd.hodei.provenance.slsa+json`)— por el esquema de tags de
referrers (`sha256-<digest>`), que sirven tanto `registry:2` como GHCR;
con `--distribution-spec v1.1-referrers-api` se usa la API de referrers
donde el registro la soporta; la verificación de registro intenta
ambos esquemas y los une, pero la suite local solo acredita el de
tags `sha256-<digest>` contra `registry:2`: el éxito por la API de
referrers no está probado en la suite.
El SPDX de Cargo no se adjunta: su sujeto es `Cargo.lock`, no la imagen,
y viaja en el bundle firmado. Las etiquetas de versión son inmutables
por convención del repo: si el tag destino ya apunta a otros bytes,
`publish-release.sh` se niega a moverlo. La comprobación previa falla
cerrada: solo un «no existe» explícito (404) del registro deja
publicar; cualquier otro error (401, 5xx, red caída) aborta antes de
copiar nada. La imagen se empuja primero bajo un tag temporal con su
digest, se verifica y se le adjuntan las attestations, y el tag de
versión se aplica al final desde el digest verificado. Límite
aceptado: sin bloqueo del registro, otro publicador podría mover el
tag entre la comprobación y su aplicación (ventana TOCTOU); la
re-resolución posterior lo detecta, no lo deshace.

Límites honestos, conservados tal cual: el push a GHCR **no** lo ejerce
la CI local (sin credenciales en este entorno; los tags publicados son
inmutables); el mecanismo queda probado extremo a extremo contra un
`registry:2` en loopback por `scripts/test-publish-release.sh` —que
acepta `HODEI_PUBLISH_E2E_DIST=<dist>` para publicar un dist real de
`package-oci.sh`— con negativos reales (digest de otra release, SBOM
manipulado en el registro, digest inexistente, attestation ausente y
error de registro al comprobar el tag, que aborta sin moverlo) que
fallan. Y la firma:
sin `RELEASE_GPG_*` del operador, la clave es efímera por build y la
verificación prueba integridad, no autenticidad externa; para pinnear
al firmante, `--expect-fingerprint` con la huella publicada fuera del
bundle. En la fase de registro, un `NOT_RUN` nunca es un éxito:
attestations ausentes o no acreditables hacen fallar
`verify-release.sh --registry`. En la fase local se conserva la
semántica previa: un `NOT_RUN` de conformidad o de bundle parcial se
imprime y la verificación local sale 0.

#### Publicación OCI del chart: del árbol fuente al registro (HSP-537)

El chart también se publica como artefacto OCI, con la versión
**derivada de `appVersion`** en el empaquetado: `helm package` recibe
`--version <appVersion> --app-version <appVersion>`, así que el
archivo publicado lleva `version: 0.7.0` y `appVersion: 0.7.0` sin
que nadie suba `Chart.yaml` a mano (su `version: 0.3.0` estática
queda intacta en la fuente y la guarda DIST-03 —`appVersion` igual a
la versión de Cargo— se lee, nunca se escribe). El empaquetado sigue
siendo reproducible con `SOURCE_DATE_EPOCH` fijo, igual que probó
HSP-269 para el paquete sin derivar, y el chart extraído del
artefacto renderiza igual que el árbol fuente salvo los campos de
versión del chart (la etiqueta `helm.sh/chart` y el campo `chart` del
ConfigMap de storage-binding, alimentados por `.Chart.Version`).

```bash
# 1. Credencial del registro destino: paso manual del operador,
#    igual que con la imagen (ningún script la lee ni la guarda).
helm registry login ghcr.io

# 2. Publicar el chart. Destino por defecto, documentado:
#    ghcr.io/rubentxu/charts (el chart queda en
#    oci://ghcr.io/rubentxu/charts/hodei-artifacts:0.7.0).
#    El empaquetado lleva SOURCE_DATE_EPOCH del commit (o el del
#    entorno) para que reempaquetar el mismo árbol dé los mismos bytes.
scripts/publish-chart.sh

# 3. El recibo queda en dist-chart/chart-publication.json (sin
#    firmar, como el de la imagen): trae el digest del manifiesto
#    OCI que instala el cliente fijado, la referencia
#    oci://...@sha256:<digest> y el sha256 del paquete .tgz.
```

`publish-chart.sh` sigue el mismo contrato que `publish-release.sh`:
el destino se fija con `--registry <prefijo>` o
`HODEI_CHART_REGISTRY`; antes de empujar resuelve el tag de versión y
falla cerrada (solo un «no existe» explícito del registro deja
publicar; un 401, un 5xx o la red caída abortan sin empujar nada); si
el tag ya existe, descarga los bytes publicados por digest y los
compara con el paquete local —bytes distintos bajo la misma versión
se rechazan (etiquetas inmutables), bytes idénticos son un éxito
idempotente sin volver a empujar—; tras el push re-resuelve el tag y
comprueba por digest que el registro guarda exactamente el paquete
construido. Límite aceptado, el mismo que en la imagen: sin bloqueo
del registro, otro publicador podría mover el tag entre la
comprobación y el push (ventana TOCTOU); la comprobación posterior lo
detecta, no lo deshace. Límites honestos: el push a GHCR **no** lo
ejerce la CI local (sin credenciales; los tags publicados son
inmutables); el mecanismo queda probado extremo a extremo contra un
`registry:2` en loopback por `scripts/test-publish-chart.sh`
(empaque → push → pull por digest → render equivalente → ensayo de
instalación sin checkout, con los negativos de inmutabilidad y de
resolución fallida). Lo ejercitado es el pull por `@digest` con
template e install en dry-run de cliente; instalar por `--version`
de tag, `helm pull --untar` o con `--wait` son formas estándar de
helm que aquí no se han ejercitado de extremo a extremo.

El cliente instala por referencia, sin checkout del repo:

```bash
# Por versión (el tag OCI es la appVersion derivada):
helm install hodei oci://ghcr.io/rubentxu/charts/hodei-artifacts \
  --version 0.7.0 -n "$NS" -f values.yaml

# Fijado por digest, como se recomienda en producción (el digest es
# el de chart-publication.json; helm resuelve el manifiesto por
# digest igual que por tag):
helm install hodei oci://ghcr.io/rubentxu/charts/hodei-artifacts@sha256:<digest> \
  -n "$NS" -f values.yaml
```

La sección «Instalación en un cliente» usa esta vía como principal;
la instalación desde el árbol git (`helm install hodei
charts/hodei-artifacts`) queda como alternativa documentada.

## Instalación en un cliente

Esta sección es el procedimiento único de instalación en un clúster
de cliente, con el fichero autocontenido
[`values-production.yaml`](values-production.yaml) (HSP-493.3/DPL-03):
un solo `-f`, sin overlays. Todo lo afirmado sobre nombres de
Secretos, claves y cableado sale de las plantillas del chart
(`templates/deployment.yaml`, `templates/dgraph.yaml`,
`templates/garage.yaml`, `templates/garage-bootstrap.yaml`,
`templates/ingress.yaml` y `templates/_storage.tpl`); si algo
discrepa, manda la plantilla. El alcance es deliberadamente el
mismo que el del chart: **el despliegue en vivo (DPL-04) se
ejecutó en el laboratorio de un nodo** con las desviaciones del
apéndice; en un clúster de cliente este procedimiento sigue
probado solo en render, y nada de lo aquí escrito declara
instalado un entorno de producción.

> **Tráfico interno en claro: supuesto explícito de esta topología.**
> En este perfil, la API habla con el Alpha de Dgraph sin TLS
> (`graph.tls.enabled: false`) y con Garage por S3 también sin TLS
> (`s3.tls: false`): ambas rutas viajan **en claro dentro del
> clúster**. Esta instalación asume una **red interna confiable**;
> la `NetworkPolicy` de este perfil viene activada (abajo) y
> limita quién puede hablar con quién, pero no cifra ese tráfico.
> Si ese
> supuesto no vale para tu clúster, no instales este perfil tal
> cual: la alternativa soportada es un **Alpha externo con TLS y
> CA** (`graph.tls` con `caConfigMap`), descrita en el apartado
> «[TLS hacia Dgraph](#tls-hacia-dgraph)».

### Qué instala `values-production.yaml`

| Pieza | Declaración | Por qué |
| --- | --- | --- |
| API | `replicaCount: 2`, imagen fijada por digest, sin estado | Rollout `RollingUpdate` bajo autoridad S3; anti-afinidad preferida entre nodos, nunca obligatoria |
| Autoridad de metadatos | Dgraph Zero/Alpha del propio chart (`dgraph.enabled: true`), Alpha único | Instalación completa sin Dgraph externo; el chart no declara cableado para más de un Alpha, así que **ningún render anuncia HA de todo el producto** |
| Autoridad de bytes | Garage gestionado `balanced`: 2 réplicas, `replicationFactor` 2, PDB con el quórum de escritura | Nivel redundante validado por el render; autocontenido, sin S3 externo. Con 2 réplicas el PDB deriva `minAvailable: 2` |
| TLS entrante | Ingress con `secretName: artifacts-tls` creado por el operador | El servicio sirve HTTP en claro y no termina TLS; lo termina el Ingress |
| Persistencia | Claims `Retain` en Dgraph (Zero y Alpha) y en Garage (meta y data) | Borrar el release no borra los datos por defecto (HSP-493.2) |
| `storageClassName` | Vacío en todo: la clase por defecto del clúster | Su `reclaimPolicy` decide el destino final de los PV; leer el aviso de desinstalación |

Los recursos (requests/límites) y las sondas se declaran
explícitamente en este fichero con los valores revisados del
chart (HSP-493.2: todo componente lleva suelo y techo, y las
sondas usan contratos distintos); los contextos de seguridad
quedan en los defaults del chart. La `NetworkPolicy` viene
**activada** en este perfil (HSP-533.2), con un CNI que la haga
cumplir como requisito declarado de la instalación: sus reglas
se han verificado por render contra los puertos reales de las
plantillas (API 3000, Alpha gRPC 9080, Garage S3 3900 y admin
3903 —incluido el reconciliador `garage-bootstrap`—, mallas
internas 5080/7080/3901 y DNS 53), y que el tráfico fluya con la
policy activa en vivo lo ensaya HSP-533.3 en el laboratorio; no
se da por probado en un clúster real (ver «Troubleshooting»).

### Escalera de entornos: laboratorio → staging → producción

Tres entornos declarados sobre el mismo chart y el mismo perfil de
producción, de menor a mayor fidelidad al cliente. Cada uno es el
perfil de producción (`values-production.yaml`) más, cuando aplica,
su override de ciclo de vida; nunca un fichero de producción distinto:

| Dimensión | Laboratorio `hodei-lab` | Staging | Producción (cliente) |
| --- | --- | --- | --- |
| Fichero | `values-production.yaml` + `values-production-lab.yaml` | `values-production.yaml` + `values-staging.yaml` | `values-production.yaml` solo |
| Host | `artifacts.127-0-0-1.nip.io` (origen efectivo publicado **con** NodePort: `https://…:30349`; el puerto es solo de este clúster) | Marcador `artifacts.staging.example.com` → sustituir por el host real del entorno | Marcador `artifacts.example.com` → sustituir por el host real del cliente |
| Retención de claims | `Retain` (reenganche entre reinstalaciones) | `Delete` en los cuatro claims (efímero: datos sintéticos recreables) | `Retain` |
| Recursos | Heredados de producción (API con 2 réplicas) | API con 1 réplica; límites a la mitad, `requests` de producción heredados intactos | `requests`/`limits` revisados declarados en el perfil |
| Topología Garage según nodos | 1 nodo Ready → `lean`, rf 1 (un nodo no agenda `balanced`) | Hereda `balanced`, rf 2 (≥2 nodos; con 1 nodo, el operador declara `lean` en su copia, con ese motivo) | `balanced`, rf 2 |
| Secretos del entorno | Los mismos nombres, valores de laboratorio en su namespace; bundle Cedar de laboratorio sembrado y declarado | Los mismos nombres, valores propios de staging en su namespace; bundle vacío heredado hasta declarar el IdP de staging | Los mismos nombres, valores del cliente en su namespace; bundle vacío hasta que el operador declare el suyo |

Lo que **nunca** cambia entre entornos (un delta que toque esto no
es un delta de ciclo de vida: es otra decisión, y no se esconde en
un override):

- **La imagen se fija siempre por digest, nunca por etiqueta.**
  Staging no declara ni `image.tag` ni `image.digest`: hereda el
  pin de producción, así que lo ensayado en staging es, byte a
  byte, lo que se promueve. (El laboratorio sí fija su propio
  digest, declarado con su motivo en su override: corre el HEAD
  probado allí, no el pin de cliente.)
- **La red va cerrada**: `networkPolicy.enabled` se hereda `true`
  de producción en los tres entornos (y su CNI sigue siendo
  requisito declarado). Staging no abre la red «para ir más
  rápido».
- **El bundle Cedar/IdP lo declara el operador del entorno**:
  el chart no trae política por defecto y producción/staging lo
  heredan vacío (sin login usable hasta declararlo). La excepción
  sembrada del laboratorio está declarada en su propio override,
  no copiada a staging.
- **Los secretos van siempre por referencia**: ningún entorno
  renderiza un `Secret` ni guarda un valor secreto en values; los
  nombres coinciden, los valores viven en el namespace de cada
  entorno.
- **El preflight va encendido**: comprueba los Secretos declarados
  contra el clúster antes de crear la API, en los tres entornos.

Instalación de staging (mismo procedimiento que producción, con
la segunda capa y el host real ya sustituido en la copia local
del operador):

```bash
helm install hodei charts/hodei-artifacts -n hodei-artifacts \
  -f charts/hodei-artifacts/values-production.yaml \
  -f charts/hodei-artifacts/values-staging.yaml
```

**Criterio de promoción de un cambio probado.** Un cambio entra
en producción subiendo la escalera, sin saltos:

1. **Laboratorio, con evidencia**: desplegado en `hodei-lab` y
   verificado allí (humo o verificación de consola según el
   cambio), no solo renderizado. El render verde es condición necesaria en
   cada escalón, nunca suficiente.
2. **Staging, con datos sintéticos**: el mismo digest (heredado)
   renderizado con la capa de staging, sembrado con datos
   sintéticos recreables — para eso existe su retención
   `Delete` — y ejercitado con el procedimiento de instalación
   del operador de ese entorno (sus Secretos, su host, su IdP si
   aplica).
3. **Producción**: copia previa (sección «Copia de seguridad y
   restauración») y `helm upgrade` con el mismo fichero ya
   promovido y el digest nuevo, si lo hay, cambiado en un solo
   sitio (sección «Actualización y rollback»). Si algo va mal,
   `helm rollback` restaura la declaración anterior, no deshace
   escrituras: eso lo gobierna la copia, no la escalera.

Si el cambio promovido es **solo de chart** (sin imagen nueva ni
cambio del contrato de datos), **no exige re-siembra**: basta el
`helm upgrade` sobre los datos existentes de cada entorno, cuyos
claims no se recrean en una actualización — es la lección del
ensayo en vivo de upgrade/rollback (HSP-544, ver «Actualización
y rollback»). Re-sembrar solo procede cuando el cambio toca
imagen o datos (staging la hace gratis: sus datos son sintéticos
y efímeros por declaración), y nunca se asume que un binario
anterior abra los datos escritos por uno nuevo.

Límite honesto: `values-staging.yaml` está probado en render y
lint por `scripts/test-helm-chart.sh`; es un esqueleto declarado,
no un entorno desplegado — ningún clúster de staging se ha
instalado todavía con esta capa.

### Prerequisitos

- **Kubernetes ≥ 1.27** (es el `kubeVersion` de `Chart.yaml`).
- **Helm** (que entienda `helm lint`/`template` con el
  `values.schema.json` del chart) y **kubectl** con acceso al
  namespace destino (`NS=hodei-artifacts` en los comandos).
- **Sin checkout del repo**: el chart se obtiene por referencia OCI
  (`helm pull oci://ghcr.io/rubentxu/charts/hodei-artifacts
  --version <appVersion>` y, para fijar por digest,
  `@sha256:<digest>`), que deja el chart completo —con su
  `values-production.yaml`— en el directorio de trabajo. La vía de
  instalación desde un árbol git queda como alternativa documentada
  en el paso a paso.
- **Un controlador de Ingress** que implemente `networking.k8s.io/v1`
  (nginx, Traefik, el del proveedor…). Sin él no hay ruta ni TLS:
  el chart renderiza el objeto `Ingress`, no el controlador.
- **Un CSI con volúmenes `ReadWriteOnce`** y una `StorageClass` por
  defecto (o fijada a mano en los valores) que los aprovisione:
  Garage pide dos claims RWO por réplica y Dgraph uno por rol.
- **Un CNI que haga cumplir `NetworkPolicy`** (Calico, Cilium…):
  este perfil la activa por defecto (HSP-533.2). Sin ese CNI las
  políticas se renderizan pero son inertes: producción significa
  red cerrada con el requisito cumplido, no abierta.
- **DNS público o corporativo que resuelva el host** elegido hacia
  la dirección del Ingress/balanceador. El placeholder
  `artifacts.example.com` **no resuelve** (comprobado): hay que
  sustituirlo por el host real en el Ingress y en
  `config.publicBaseUrl`.
- **openssl** en la máquina del operador, para generar los valores
  de laboratorio y, si aplica, el certificado autofirmado.
- **Una credencial de pull de GHCR** para la imagen de la API: el
  paquete `ghcr.io/rubentxu/hodei-artifacts-api` es privado
  (verificado al resolver el digest en 2026-12-16), así que sin
  `imagePullSecret` los pods de la API caen en `ErrImagePull`. Las
  imágenes de Dgraph, Garage y el reconciliador (`curlimages/curl`)
  son públicas y llevan digest fijado en el chart.

Antes de tocar el clúster, el render debe salir limpio
(`scripts/test-helm-chart.sh` lo garantiza en CI local):

```bash
helm lint charts/hodei-artifacts -f charts/hodei-artifacts/values-production.yaml
helm template hodei charts/hodei-artifacts -n hodei-artifacts \
  -f charts/hodei-artifacts/values-production.yaml >/dev/null && echo render-ok
```

### Secretos y CA: qué crea el operador y con qué claves

El chart **nunca renderiza un `Secret`**: solo referencia objetos
existentes, y `values-production.yaml` declara exactamente estos
nombres (los mismos que crean los comandos siguientes; no hay
segundo nombre válido en ningún sitio):

| Secret (en el namespace) | Tipo | Claves exactas | Quién la consume |
| --- | --- | --- | --- |
| `hodei-image-pull` | `kubernetes.io/dockerconfigjson` | (config de registro) | `imagePullSecrets` de la API (GHCR privado) |
| `hodei-dgraph-credentials` | `Opaque` | `password` | Login ACL de la API contra el Alpha (`graph.credentials.passwordKey`) |
| `hodei-dgraph-acl` | `Opaque` | `hmac-secret` | Secreto HMAC de la ACL del Alpha, montado en `/dgraph/secrets/` (`dgraph.aclSecretKey`) |
| `hodei-s3` | `Opaque` | `access-key-id`, `secret-access-key` | La API contra Garage y el reconciliador que importa el par (`s3.accessKeyIdKey`/`secretAccessKeyKey`) |
| `hodei-garage` | `Opaque` | `rpc-secret`, `admin-token` | El motor de Garage y el reconciliador (`garage.rpcSecretKey`/`adminTokenKey`) |
| `hodei-runtime` | `Opaque` | `auth-jwt-secret`, `metadata-signer-armor` | Firmante de metadatos (`optional: true`, siempre consumido si está); secreto JWT solo si se declara el bundle `security` completo (ver siguiente nota) |
| `artifacts-tls` | `kubernetes.io/tls` | `tls.crt`, `tls.key` | El Ingress (`ingress.tls[].secretName`) |

**CA de Dgraph: en esta topología no se crea ninguna, porque el
Alpha interno viaja en claro.** Con `dgraph.enabled: true` el
chart no configura TLS en su Alpha (`templates/dgraph.yaml` no
declara certificados ni flags TLS) y `values-production.yaml`
pone `graph.tls.enabled: false`, así que el volumen `dgraph-ca`
ni siquiera se renderiza. Esa ausencia es la cara visible del
aviso de tráfico interno en claro al principio de esta sección:
si tu red interna no es confiable, este perfil no es el tuyo y
la CA deja de ser opcional: usa un Alpha **externo** con TLS
(`graph.tls.caConfigMap` con la clave `ca.crt`, como documenta
el apartado «TLS hacia Dgraph» más abajo).

Generación para laboratorio (valores fuertes y desechables; en
producción, los mismos comandos con valores custodiados en el
gestor de secretos del operador — nunca en el repo; la excepción
es la contraseña ACL, que arranca con el valor por defecto de
Dgraph y se rota tras instalar, paso 5 de la instalación):

```bash
export NS=hodei-artifacts
kubectl create namespace "$NS"

# 1) Pull de la imagen privada en GHCR (un PAT con read:packages).
#    Con gh ya autenticado en esta máquina, su token sirve:
kubectl create secret docker-registry hodei-image-pull -n "$NS" \
  --docker-server=ghcr.io \
  --docker-username="<usuario-ghcr>" \
  --docker-email="<email-del-operador>" \
  --docker-password="$(gh auth token)"

# 2) Par de claves S3/Garage que la API usará. El identificador de
#    Garage exige el formato GK + 24 hexadecimales; el reconciliador
#    lo importa tal cual en el primer arranque y Garage no admite
#    recrear un id ya usado ni cambiar su secreto a posteriori.
kubectl create secret generic hodei-s3 -n "$NS" \
  --from-literal=access-key-id="GK$(openssl rand -hex 12)" \
  --from-literal=secret-access-key="$(openssl rand -hex 32)"

# 3) Motor de Garage: secreto RPC interno y token de admin.
kubectl create secret generic hodei-garage -n "$NS" \
  --from-literal=rpc-secret="$(openssl rand -hex 32)" \
  --from-literal=admin-token="$(openssl rand -base64 32)"

# 4) ACL de Dgraph: HMAC del Alpha (>= 32 bytes) y contraseña de la
#    cuenta de servicio (userid `groot`, namespace 0 por defecto en
#    el chart). Un Alpha fresco nace con la contraseña por defecto
#    de Dgraph para `groot` (`password`): el chart no crea cuentas
#    ni fija contraseñas, así que este Secret arranca con ese valor
#    por defecto para que la API pueda hacer su primer login, y la
#    contraseña se rota justo después de instalar (paso 5 de
#    «Instalación paso a paso»). Un valor aleatorio aquí sin rotar
#    el Alpha detrás dejaría a la API sin login ACL.
kubectl create secret generic hodei-dgraph-acl -n "$NS" \
  --from-literal=hmac-secret="$(openssl rand -hex 32)"
kubectl create secret generic hodei-dgraph-credentials -n "$NS" \
  --from-literal=password="password"   # defecto de Dgraph: solo bootstrap, rotar tras instalar

# 5) Runtime opcional (claves optional: true en la plantilla, ver el
#    troubleshooting): el secreto JWT se genera aquí, pero la
#    plantilla solo lo consume si declaras el bundle `security`
#    completo (los cuatro values; ver «Secretos») — en este perfil,
#    sin bundle, la clave queda inerte y NO debe inyectarse sola
#    (el arranque lo rechazaría); la armadura del firmante es una
#    clave OpenPGP exportada por el operador
#    (docs/community/operations.md, sección 2), nunca un random.
kubectl create secret generic hodei-runtime -n "$NS" \
  --from-literal=auth-jwt-secret="$(openssl rand -hex 32)" \
  --from-literal=metadata-signer-armor="$(cat /ruta/al/firmante.asc)"
```

Certificado TLS del Ingress (lo crea el operador; el chart solo
declara `secretName: artifacts-tls`):

```bash
# Con un certificado ya emitido (ACME manual, CA corporativa…):
kubectl create secret tls artifacts-tls -n "$NS" \
  --cert=/ruta/a/tls.crt --key=/ruta/a/tls.key
```

Alternativa **cert-manager** (documentada, **no activada** en
`values-production.yaml`): con cert-manager instalado en el
clúster, basta anotar el Ingress y dejar que poble el mismo
Secret; no se crea a mano ni antes ni después:

```yaml
# Fragmento alternativo sobre los valores de producción:
ingress:
  annotations:
    cert-manager.io/cluster-issuer: letsencrypt-prod  # o tu ClusterIssuer
  # tls sigue declarando secretName: artifacts-tls; cert-manager lo rellena.
```

**Prohibido cometer secretos**: ni estos valores generados, ni el
PAT de GHCR, ni el certificado con su clave, ni una exportación de
`kubectl get secret -o yaml`. Los únicos artefactos versionables
son referencias por nombre, como las que ya lleva
`values-production.yaml`. Si un valor de laboratorio se escribió en
un fichero temporal, se borra al terminar (p. ej. `shred -u`);
los comandos de arriba no escriben los secretos en disco.

### Preflight de instalación: fallar pronto, con el remedio en el mensaje

Los secretos los crea el operador a mano, y hasta ahora un olvido
(un Secret sin crear, una clave ausente) se descubría con el pod de
la API condenado en bucle, sin otro diagnóstico que `ErrImagePull`
de volumen o un error de arranque genérico (el caso DPL-04: un
secreto suelto sin el bundle completo y ningún pod arrancando).
Con `preflight.enabled: true` —encendido en
`values-production.yaml`, apagado por defecto en el chart— Helm
ejecuta un hook `pre-install`/`pre-upgrade` (Job de un solo intento
y deadline acotado) que, **antes de crear la API**, comprueba
contra el clúster:

- que cada Secret declarado en tus valores existe en el namespace
  de la instalación, y
- que contiene las claves que el despliegue consume de él.

La lista de comprobaciones la genera la plantilla desde los
valores al renderizar (nunca está escrita a mano en el script):
`graph.credentials` siempre; el par S3 solo bajo
`storageBinding.credentialMode: secretRef`; `garage` solo con
`garage.enabled`; el HMAC de `dgraph` solo con `dgraph.enabled`;
la clave del firmante siempre que declares
`secrets.existingSecret`, y la clave JWT solo cuando el bundle de
autenticación está declarado completo (cuando no lo está, la
plantilla ni siquiera la inyecta: es el caso DPL-04, ya cubierto
en el render); la clave de *trusted publishers* solo si la
declaras; y cada clave de `signing.keys` si declaras
`signing.existingSecret`. Si el mismo Secret sirve a varios
consumidores (p. ej. `hodei-runtime` para el firmante, el JWT y
publishers), la lista une sus claves en una sola comprobación.

Si algo falta, el hook lista **todos** los problemas y el remedio
de cada uno (el comando de creación orientativo con el nombre y
las claves declaradas, sin ningún valor), y la instalación aborta
ahí: nada llega a crearse de la aplicación. Si todo está, el hook
pasa en silencio tras una línea `preflight OK: verified N declared
secrets (M keys)…` y la instalación sigue su curso. El Job se
borra tras pasar; si falla, su pod queda para leer el log con
`kubectl logs`.

Límites que conviene saber:

- **El hook solo lee nombres de claves, nunca valores.** Pide cada
  Secret a la API y descarta los valores al parsear; el log jamás
  contiene un secreto. Por eso tampoco valida el *contenido* (que
  la clave JWT tenga 32+ bytes, que el formato del id S3 sea el de
  Garage…): eso sigue siendo responsabilidad de los valores que
  creas con los comandos de arriba.
- **No sustituye la creación de los secretos.** Crear los siete
  (o los que tu perfil declare) sigue siendo el paso previo del
  operador; el preflight solo convierte el olvido en un error
  inmediato y accionable en vez de un pod en bucle.
- **No comprueba** el Secret TLS del Ingress (puede provisionarlo
  cert-manager de forma asíncrona tras el install), ni
  `imagePullSecrets` (su ausencia se ve como `ErrImagePull` al
  tirar de la imagen privada), ni los ConfigMap de CA: ninguno es
  una referencia `secretKeyRef` del despliegue.
- **RBAC mínimo y propio:** una ServiceAccount dedicada
  (`<release>-preflight`, nunca la de la API), un Role con solo
  `get` sobre los Secret declarados (`resourceNames`, en este
  namespace) y su RoleBinding. Quedan instalados con la release y
  Helm los retira en el upgrade/uninstall. Si tu política de red
  deniega por defecto los pods sin NetworkPolicy propia, el Job
  necesita además egress al API server: sin él, el hook falla
  diciendo que no alcanza el clúster, nunca en silencio.
- **Imagen:** la misma que el reconciliador de Garage
  (`curlimages/curl`, pin compartido en values): trae shell y
  `curl`, y el hook habla con el API server con el token del pod.
  La imagen oficial de `kubectl` no trae shell, así que un Job
  con script no puede correr en ella sin otra imagen nueva.

En laboratorios efímeros (o si el clúster de destino no permite
hooks) se salta con el knob, sin tocar ningún otro valor:

```bash
helm install hodei "$CHART_DIR" -n "$NS" \
  -f /ruta/operador/values.yaml --set preflight.enabled=false
```

Con `preflight.enabled: false` la plantilla no renderiza nada y
el render es byte a byte el de siempre.

### Instalación paso a paso

1. **Obtén el chart por referencia OCI y copia los valores,
   sustituyendo los placeholders en tu copia**
   (nunca edites el fichero del repo con el host real si luego lo
   vas a versionar en otro sitio con secretos cerca; las
   sustituciones son las declaraciones del operador que lista la
   cabecera del fichero —host, rango de pods, clase de Ingress y
   certificado si aplican, `storageClass` si la de defecto no
   sirve, y el bundle `security` de su IdP si la consola debe ser
   usable—). La versión es la `appVersion` publicada (0.7.0) y el
   digest, el de `chart-publication.json` de la publicación; la
   extracción deja el chart —con su `values-production.yaml`— sin
   necesidad de checkout:

   ```bash
   helm pull oci://ghcr.io/rubentxu/charts/hodei-artifacts \
     --version 0.7.0 --untar   # o fijado: .../hodei-artifacts@sha256:<digest>
   export CHART_DIR="$PWD/hodei-artifacts"
   cp "$CHART_DIR/values-production.yaml" /ruta/operador/values.yaml
   # Sustituir artifacts.example.com (ingress.hosts y config.publicBaseUrl)
   # y el rango de dgraph.securityWhitelist por el real del clúster.
   ```

   Alternativa desde git: con un checkout del repo, `CHART_DIR` es
   `charts/hodei-artifacts` y el resto del procedimiento no cambia.

   El rango de pods se deriva del clúster, no se adivina: el
   guardian ACL solo acepta logins desde esas IPs/CIDRs y un rango
   que no cubra al pod de la API hace fallar su login sin causa
   visible. Parte de los CIDR por nodo y únelos con `;` si hay
   varios (el formato lo valida la plantilla):

   ```bash
   kubectl get nodes -o jsonpath='{.items[*].spec.podCIDR}'; echo
   # Ejemplo de declaración: securityWhitelist: 10.244.0.0/16;10.245.0.0/16
   # Ojo: en nodos con Calico como CNI (microk8s con el addon calico)
   # spec.podCIDR viene VACÍO — verificado en vivo en hodei-lab
   # (DPL-04), donde los pods viven en 10.1.32.x — y la red de pods
   # es el CIDR del IPPool de Calico:
   kubectl get ippools.crd.projectcalico.org \
     -o jsonpath='{.items[0].spec.cidr}'; echo
   # declarado como securityWhitelist: 10.1.0.0/16 en ese laboratorio.
   ```

2. **Crea los Secretos** de la sección anterior en el namespace
   (incluido `artifacts-tls`). Si falta uno obligatorio, el pod no
   arranca: Kubernetes no crea referencias colgantes en silencio.
   Con el perfil de producción, además, el preflight de instalación
   (sección anterior) lo detecta al instalar, antes de crear la API,
   y nombra el secreto o la clave que falta con su remedio.

3. **Revisa el render final** contra tu copia (diff humano antes
   de aplicar; ningún valor secreto puede aparecer):

   ```bash
   helm template hodei "$CHART_DIR" -n "$NS" \
     -f /ruta/operador/values.yaml > /tmp/hodei-render.yaml
   grep -c 'kind: Secret' /tmp/hodei-render.yaml   # esperado: 0
   ```

4. **Instala** por referencia OCI (con `CHART_DIR` de git, la
   alternativa es `helm install hodei "$CHART_DIR"`, igual que
   antes):

   ```bash
   # Por versión publicada, o fijado por digest con @sha256:<digest>:
   helm install hodei oci://ghcr.io/rubentxu/charts/hodei-artifacts \
     --version 0.7.0 -n "$NS" \
     -f /ruta/operador/values.yaml --wait --timeout 20m
   ```

   El `--timeout` holgado no es decoración: el reconciliador de
   Garage es un init container que espera a que los 2 miembros
   estén conectados antes de declarar el layout (espera por
   defecto de 600 s), y `helm --wait` espera a que el pod de la
   API esté Ready, que no puede ocurrir hasta que el bucket y la
   clave existen. La primera instalación tarda lo que tarden el
   aprovisionamiento de volúmenes, Dgraph y ese layout.

5. **Rota la contraseña de `groot` en el Alpha y reinicia la API
   con la nueva.** Hasta aquí, la contraseña vigente en el Alpha
   es el valor por defecto público de Dgraph (`password`): la
   instalación no se da por buena ni se entrega con ese valor en
   pie. Hazlo en la misma ventana de instalación, antes de dar
   el servicio por operativo:

   ```bash
   # 5a) Rotar en el Alpha. El canal verificado en la imagen
   #     fijada del chart (docker.io/dgraph/dgraph:v25.5.1@sha256:f7459f39…)
   #     es su CLI ACL: el subcomando `mod` («modify a user's
   #     password») con los flags `--user`, `--new_password` y
   #     `--guardian-creds user=…;password=…;namespace=…`, tal
   #     como los imprime `dgraph acl mod --help` en esa imagen.
   #     No se documenta ninguna mutación GraphQL de rotación:
   #     no hay nombre verificado para ella en esta imagen.
   #     Se ejecuta dentro del pod del Alpha (la imagen lleva el
   #     binario y su IP de pod está en la whitelist del guardian;
   #     desde tu máquina el login ACL no entra en rango):
   kubectl exec -it -n "$NS" hodei-hodei-artifacts-dgraph-alpha-0 -- \
     dgraph acl mod --user groot --new_password \
     --guardian-creds "user=groot;password=password;namespace=0"
   # (-it: el CLI pide la contraseña nueva por el terminal; no
   #  va en argv. La contraseña actual sí va en --guardian-creds,
   #  con el formato de la ayuda: en esta primera rotación es el
   #  valor por defecto ya público. En automatización sin terminal
   #  interactivo, el `exec -it` no basta (el CLI falla con
   #  «inappropriate ioctl for device» al leer la contraseña):
   #  envuelve el mismo comando en un pty real dentro del pod,
   #  p. ej. `script -qec "dgraph acl mod …" /dev/null` alimentado
   #  por stdin — verificado así en DPL-04.)
   ```

   Con otro nombre de release, el pod del Alpha es
   `<release>-hodei-artifacts-dgraph-alpha-0` (derívalo con
   `kubectl get pods -n "$NS"`). Después, lleva la contraseña
   rotada al Secret que consume la API y reinicia sus pods: la
   variable llega por `secretKeyRef`, así que sin reinicio el
   pod sigue con la contraseña vieja en memoria.

   ```bash
   # 5b) Actualizar el Secret (sin imprimir el valor) y reiniciar:
   kubectl create secret generic hodei-dgraph-credentials -n "$NS" \
     --from-literal=password="<contraseña rotada>" \
     --dry-run=client -o yaml | kubectl apply -f -
   kubectl rollout restart deployment/hodei-hodei-artifacts -n "$NS"
   kubectl rollout status deployment/hodei-hodei-artifacts -n "$NS" --timeout=300s
   ```

   La verificación de la sección siguiente
   (`/health/ready`) confirma el login ya con la contraseña
   rotada. Si la rotación falla, no dejes la instalación en pie
   con el valor por defecto: para la API (`kubectl scale
   deployment/hodei-hodei-artifacts -n "$NS" --replicas=0`) y
   repite el paso hasta cerrarlo. El riesgo, acotado pero real
   mientras dure la ventana, es que quien alcance el Alpha
   desde el rango de la whitelist entre como `groot` con una
   contraseña pública; el Service del Alpha es interno y sin
   ruta por el Ingress, y el login del guardian solo acepta los
   rangos declarados en `dgraph.securityWhitelist`. Los nombres
   de subcomando y flags salen de la ayuda de la imagen fijada;
   el ejercicio completo en un clúster real sigue siendo
   DPL-04, como el resto de esta sección.

### Espejado a un registro del cliente (imagen y chart)

Para instalaciones sin salida a GHCR, la solución completa —la
imagen de DIST-01 y este chart— se espeja al registro del cliente y
se instala desde allí. El chart ya admite el destino sin tocar una
plantilla: `image.repository` e `image.digest` son sobrescribibles y,
con digest declarado, el chart instala `<repository>@<digest>` (el
tag se ignora). Paso a paso, desde la máquina del operador (la única
que necesita alcanzar ambos registros; el clúster destino solo habla
después con el registro del cliente):

1. **Imagen al registro del cliente, por digest.** Desde el bundle
   firmado de la release, la cadena única de DIST-01 publica imagen y
   attestations en el destino:

   ```bash
   helm registry login <registro-cliente>   # y el login de podman/oras
   scripts/publish-release.sh \
     --registry <registro-cliente>/hodei-artifacts-api dist
   # El digest publicado queda en dist/publication.json y es el
   # oci.archive_manifest_digest del manifest firmado: no se mueve.
   ```

2. **Chart al registro del cliente, por digest.** El mismo
   procedimiento de publicación, con el prefijo del cliente:

   ```bash
   scripts/publish-chart.sh --registry <registro-cliente>/charts
   # El digest del chart queda en dist-chart/chart-publication.json,
   # junto al sha256 del paquete .tgz publicado.
   ```

3. **Comprueba el espejo antes de instalar.** Los dos digests son
   los que llevará la instalación; el tag de versión del chart debe
   resolver al digest del recibo y el paquete descargado debe ser
   byte a byte el publicado:

   ```bash
   oras resolve <registro-cliente>/charts/hodei-artifacts:0.7.0
   helm pull oci://<registro-cliente>/charts/hodei-artifacts@sha256:<digest-chart> \
     -d /tmp/espejo && sha256sum /tmp/espejo/*.tgz
   # esperado: el sha256 package de chart-publication.json
   ```

4. **Instala desde el espejo**, fijando chart e imagen por digest y
   apuntando la imagen al registro del cliente (si el espejo es
   privado, el Secret `hodei-image-pull` se crea contra
   `<registro-cliente>` en vez de contra GHCR; el resto de Secretos
   no cambia):

   ```bash
   helm install hodei \
     oci://<registro-cliente>/charts/hodei-artifacts@sha256:<digest-chart> \
     -n "$NS" -f /ruta/operador/values.yaml \
     --set image.repository=<registro-cliente>/hodei-artifacts-api \
     --set image.digest=sha256:<digest-imagen> \
     --wait --timeout 20m
   ```

Con el espejo verificado, el destino no necesita salida a GHCR: Helm
resuelve el chart en el registro del cliente (o en la extracción del
paso 3) y los nodos tiran la imagen de ese mismo registro. Lo que el
espejo no mueve son las imágenes de terceros que el chart declara
con digest fijado (Dgraph, Garage y el reconciliador): si el clúster
tampoco puede alcanzar sus registros públicos, hay que espejarlas
igual y sobrescribir sus referencias en los valores —eso queda fuera
de este procedimiento y no se da por hecho en ningún render.

### Verificación tras la instalación

```bash
# Rollouts completos (API, y los StatefulSets de Dgraph y Garage):
kubectl rollout status deploy/hodei-hodei-artifacts -n "$NS" --timeout=300s
kubectl rollout status statefulset/hodei-hodei-artifacts-garage -n "$NS" --timeout=300s
kubectl rollout status statefulset/hodei-hodei-artifacts-dgraph-alpha -n "$NS" --timeout=300s
kubectl get pods,pvc,ingress -n "$NS"   # claims Bound, ADDRESS en el Ingress
kubectl get networkpolicy -n "$NS"      # esperado: 4 (API, Dgraph Zero/Alpha, Garage)
```

Los nombres llevan el release (`hodei` en los ejemplos): con otro
nombre de release, derívalos con `helm list -n "$NS"` y
`kubectl get deploy,sts -n "$NS"`. Después, por la ruta pública:

```bash
export HOST=artifacts.example.com   # tu host real, ya sustituido
curl -fsS "https://$HOST/health/ready"        # readiness real (Alpha + S3)
curl -fsS "https://$HOST/health"              # {"status":"healthy",...}
curl -fsSI "https://$HOST/"                   # la consola web, mismo origen
curl -fsS "https://$HOST/api-docs/openapi.json" \
  | python3 -c "import json,sys; print(json.load(sys.stdin)['info']['version'])"
# esperado: 1.0.0  (la versión del contrato que sirve la imagen fijada
# en el corte integrado UX (HSP-513..519), tag 0.7.0-main-d233337-fix1,
# SHA d233337a331daa521bba12cf36e4cc24355b8f09; la anterior de HSP-512
# (0.7.0-main-4930971-fix1) tambien servia 1.0.0 y la 0.7.0 servia 2.1.0,
# verificado en vivo en DPL-04; la verificación en vivo de la imagen UX
# quedó pendiente por la caída del nodo del laboratorio, ver
# values-production.yaml)

kubectl logs -n "$NS" deploy/hodei-hodei-artifacts -c api --tail=100
```

**La consola servida no es la consola usable: comprueba el login
(HSP-516).** Que `GET /` responda 200 solo prueba que el Service
sirve la página; no prueba que nadie pueda entrar. Sin el bundle
`security` declarado no hay autenticador configurado: ningún token
es aceptable, todo responde `401` y no existe camino de primer
dato, aunque la API esté sana y Ready (verificado en vivo en el
laboratorio: todo parecía listo y la consola era inusable). Haz
esta comprobación **en este paso**, antes de dar el despliegue por
bueno:

```bash
# ¿Está declarado el bundle en lo instalado? (sin imprimir secretos)
kubectl exec -n "$NS" deploy/hodei-hodei-artifacts -c api -- printenv \
  | grep -c '^HODEI_SECURITY__AUTH_JWT_SECRET='    # 0 = sin bundle
helm get values hodei -n "$NS" --all | grep -A6 '^security:'
# (con el bundle declarado, la segunda lectura muestra los cuatro
#  valores de security.*; sin declarar, se ven vacíos.)
```

- **Sin bundle (`0`): el despliegue NO está listo para la consola**,
  aunque todo lo anterior responda. No lo des por bueno ni lo
  entregues como listo. El remedio exacto es declarar el bundle
  completo y actualizar:

  ```yaml
  # Fragmento sobre tu copia de valores (HSP-533.1): el chart
  # renderiza y monta el bundle desde TU contenido declarado en
  # values — no trae política por defecto. Parte de
  # config/examples/ (el schema de examples declara las 26 acciones
  # Artifacts más Admin::AccessAdminApi; el de config/community/
  # no declara el namespace Admin y no sirve con la superficie
  # administrativa abierta), sustituye el principal por el real y
  # extiende los permits según src/actions.rs. Si no quieres pegar
  # el contenido en values, pásalo al ejecutar helm con
  # --set-file security.authorizationBundle.policiesCedar=<fichero>
  # --set-file security.authorizationBundle.schemaJson=<fichero>
  # (ver el apartado del bundle en «Secretos»). La vía externa —
  # tu ConfigMap/Secret montado con extraVolumes, como el histórico
  # hodei-lab-cedar del laboratorio — sigue funcionando igual, con
  # security.authorizationBundle desactivado.
  security:
    authIssuer: "https://issuer.hodei-lab.example"  # el emisor que firmará los tokens
    authAudience: "hodei-artifacts"
    # Sin declarar authorizationPolicyPath/authorizationSchemaPath,
    # el chart monta sus ficheros en /etc/hodei/policies.cedar y
    # /etc/hodei/schema.json y renderiza esas rutas en el entorno.
    authorizationBundle:
      enabled: true
      policiesCedar: |-
        permit(principal == Iam::User::"hrn:hodei:iam::lab:User/ux-tester", action == Artifacts::Action::"ReadRepository", resource);
      schemaJson: |-
        { … contenido literal completo de config/examples/schema.json … }
  secrets:
    existingSecret: hodei-runtime        # clave auth-jwt-secret (el perfil de producción ya lo declara)
  ```

  ```bash
  helm upgrade hodei charts/hodei-artifacts -n "$NS" \
    -f /ruta/operador/values.yaml --wait --timeout 20m
  ```

  La alternativa honesta, si la instalación es sin consola a
  propósito, es `console.enabled: false` (sin bundle y sin consola
  no hay trampa); y un perfil que quiera el error en el render en
  vez del aviso declara además
  `security.requireBundleForConsole: true` (el render falla con el
  remedio en el mensaje). La nota de Helm al instalar ya avisa de
  este caso; esta comprobación es la que lo convierte en «no
  listo».

- **Con bundle declarado: prueba de login con un token de
  laboratorio.** No hay endpoint de login: la consola pide un token
  y la API lo verifica en cada llamada, así que la prueba es una
  llamada autenticada. Acuña un HS256 con el secreto del Secret
  (mismo algoritmo que `scripts/community-quickstart.sh`), con
  `iss`/`aud` iguales a los declarados arriba y `sub`/`account`
  iguales al principal que concede tu política (aquí, el ejemplo de
  laboratorio `lab`/`ux-tester`; sustituye por los de tu bundle):

  ```bash
  JWT_SECRET=$(kubectl get secret hodei-runtime -n "$NS" \
    -o jsonpath='{.data.auth-jwt-secret}' | base64 -d)
  b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
  mint_token() {
    local secret="$1" account="$2" user="$3" issuer="$4" audience="$5" ttl="$6"
    local now expires header payload signature
    now="$(date +%s)"; expires=$(( now + ttl ))
    header="$(printf '{"alg":"HS256","typ":"JWT"}' | b64url)"
    payload="$(printf '{"sub":"hrn:hodei:iam::%s:User/%s","account":"%s","iss":"%s","aud":"%s","exp":%s}' \
      "$account" "$user" "$account" "$issuer" "$audience" "$expires" | b64url)"
    signature="$(printf '%s' "$header.$payload" \
      | openssl dgst -sha256 -mac HMAC -macopt "key:$secret" -binary | b64url)"
    printf '%s.%s.%s' "$header" "$payload" "$signature"
  }
  TOKEN=$(mint_token "$JWT_SECRET" lab ux-tester \
    "https://issuer.hodei-lab.example" "hodei-artifacts" 3600)
  unset JWT_SECRET
  curl -sS -o /dev/null -w '%{http_code}\n' \
    -H "Authorization: Bearer $TOKEN" \
    "https://$HOST/api/v1/catalog/repositories"   # esperado: 200
  ```

  `200` = el token verifica y la política concede la lectura: el
  login funciona (pega ese token en la consola y entra). `403`
  también prueba que el login funciona —el secreto, el emisor y la
  audiencia verificaron; lo que falta es el permiso en la política—.
  `401` con bundle declarado significa que el secreto, el `iss`/`aud`
  o la caducidad no coinciden con lo declarado: no es un problema
  de permisos (un `401` nunca lo es). Y `401` sin bundle es el caso
  de arriba: ningún token servirá hasta declararlo.

Si el Ingress aún no tiene IP pública o `ADDRESS` sale vacío, eso
es del controlador/balanceador, no del chart: ver
«Troubleshooting». El ConfigMap `<release>-storage-binding` lleva
la proyección declarada (proveedor, perfil, redundancia,
retenciones) sin valores secretos: es la primera comprobación
humana de que lo instalado es lo declarado.

**Crear el primer dato tras instalar: no hay camino en este
perfil (verificado en vivo en DPL-04).** Una instalación recién
hecha con `values-production.yaml` no ofrece ninguna vía
documentada para dar de alta el primer dato por API: la
superficie administrativa queda cerrada (la configuración de la
imagen declara `admin_api_enabled = false` y el perfil no activa
`security.adminApiEnabled`), este perfil no declara
el bundle `security` (sin autenticador configurado, el gate
mantiene la superficie cerrada y el OpenAPI desplegado no expone
ni rutas de creación ni esquemas de seguridad), y no existe
endpoint de login, token de bootstrap ni primer usuario en
ningún value. Publicar por la superficie raw sin credenciales
responde `401`. Esto es el mismo caso sin bundle del paso de
verificación anterior (HSP-516): allí está el remedio de valores
completo, y aquí solo se constata que, sin declararlo, tampoco hay
primer dato. Para poblar por API hace falta lo que ese paso
describe para el login —declarar el bundle `security` completo con
política y esquema reales (renderizados y montados por el chart
con `security.authorizationBundle`, o montados por ti con
`extraVolumes`)— y además habilitar el interruptor con
`security.adminApiEnabled: true` en tus valores del chart
(HSP-533.1; sin ese value, el equivalente sigue siendo el env
`HODEI_SECURITY__ADMIN_API_ENABLED` vía `extraEnv` o tu capa de
configuración de la imagen). Con el bundle y el interruptor
declarados, el principal operador del apartado del bundle puede
ejercer la superficie administrativa (incluido
`Admin::AccessAdminApi` en su política) y crear el primer dato;
el esquema debe ser el completo de `config/examples/`, que sí
declara el namespace `Admin`.
Hasta entonces, el testigo de persistencia de una instalación
recién hecha es a nivel de almacén —un objeto en el bucket de
Garage escrito y releído con el par S3 del operador (la
superficie de copia de abajo)—, que es el que sobrevive a
`helm upgrade`, `helm uninstall` y reinstalación por la
retención `Retain` de los claims; así se ensayó en DPL-04.

### Actualización y rollback

Antes de actualizar, **copia** (sección «Copia de seguridad y
restauración», más abajo): sin copia
previa no hay red de seguridad, y `docs/community/operations.md`
§5.2 es explícito en que no existe un procedimiento de rollback
de datos probado. Dicho eso, el procedimiento con Helm es:

```bash
# 1) Resolver el digest nuevo del registro (nunca fijar a ojo) y
#    editar SOLO image.digest en tu copia de valores. Ejemplo con
#    la sesión gh del operador (token+manifiesto vía curl):
REG_TOKEN=$(curl -sS -u "$(gh api user --jq .login):$(gh auth token)" \
  "https://ghcr.io/token?service=ghcr.io&scope=repository:rubentxu/hodei-artifacts-api:pull" \
  | python3 -c "import json,sys; print(json.load(sys.stdin)['token'])")
curl -sS -I -H "Authorization: Bearer $REG_TOKEN" \
  -H "Accept: application/vnd.oci.image.manifest.v1+json" \
  "https://ghcr.io/v2/rubentxu/hodei-artifacts-api/manifests/<tag-nueva>" \
  | grep -i '^docker-content-digest:'

# 2) Actualizar con el mismo fichero (ya con el digest nuevo):
helm upgrade hodei charts/hodei-artifacts -n "$NS" \
  -f /ruta/operador/values.yaml --wait --timeout 20m

# 3) Si algo va mal, volver a la revisión anterior de Helm:
helm rollback hodei -n "$NS" --wait --timeout 20m
```

Qué se conserva en una actualización: los claims (Garage meta/data
y Dgraph Zero/Alpha) no se recrean; el reconciliador de Garage es
aditivo e idempotente (no reescribe roles ya asignados y reaplica
el permiso de la clave), así que un rollback tampoco pelea con el
layout convergido. El rollout de la API en esta topología es
`RollingUpdate`; el aviso de `Recreate` aplica **solo** al perfil
`filesystem`/Nano (un escritor sobre el claim CAS, ver el apartado
«Perfil Nano»): cada upgrade suyo tiene una interrupción breve a
cambio de no abrir nunca dos escritores.

Límites que no hay que disfrazar de procedimiento: `helm rollback`
restaura la **declaración** anterior (incluido el digest fijado en
esa revisión), no deshace escrituras. No existe matriz de
compatibilidad API↔Dgraph/Garage declarada ni probada entre
versiones: `operations.md` §5.2 afirma que una copia solo se
restaura sobre una instalación limpia y que no cabe asumir que el
binario anterior abra los datos del nuevo. Si la versión nueva ya
escribió metadatos, el camino honesto no es «subir y bajar»: es
restaurar la copia previa (abajo) sobre una instalación limpia.

### Desinstalación y destino de los datos

```bash
helm uninstall hodei -n "$NS"
kubectl get pvc,pv -n "$NS"   # qué sobrevive, antes de tocar nada
```

Al desinstalar, Helm borra lo que el chart creó (API, Dgraph,
Garage, Ingress, ConfigMaps del chart, PDB). **No borra**:

- **Los claims de Dgraph y Garage**: su política declarada es
  `Retain` (`whenDeleted`/`whenScaled`), así que los PVC de
  `meta`, `data`, `alpha-data` y `zero-data` sobreviven a la
  desinstalación con los datos dentro.
- **Los Secretos del operador** (`hodei-s3`, `hodei-garage`,
  `hodei-dgraph-*`, `hodei-runtime`, `hodei-image-pull`,
  `artifacts-tls`): el chart nunca los creó y Helm no los toca.
  Se borran a mano cuando se decida (`kubectl delete secret …`).

El destino final lo dicta la **`reclaimPolicy` de la
StorageClass**, no el chart: con `Retain`, borrar el PVC deja el PV
`Released` con los datos intactos a la espera de limpieza manual;
con `Delete`, el PV y los datos desaparecen con el PVC. Antes de
desinstalar, mira cuál es la tuya:

```bash
kubectl get storageclass
kubectl get pv   # columna RECLAIM POLICY, por PV aprovisionado
```

Para limpiar los datos **a propósito** (y solo entonces), lista
los claims, confirma uno a uno que son de esta instalación y
bórralos; con PV `Retain`, limpia después también el PV o su
volumen en el CSI:

```bash
kubectl get pvc -n "$NS"
kubectl delete pvc -n "$NS" <claim-meta> <claim-data> <claim-alpha> <claim-zero>
kubectl get pv   # los Released con Retain se retiran a mano (delete pv / volumen CSI)
```

### Copia de seguridad y restauración: responsabilidad del operador

El producto no trae herramienta de copia en este perfil
(`operations.md` §4: la herramienta histórica operaba sobre el
motor retirado; **no hay copia en caliente programada, ni
restauración parcial, ni API HTTP de copia** — por HTTP solo
existe el `scrub` administrativo). La copia es la conjunción de
dos superficies que el operador ejecuta con lo que Dgraph y
Garage ya exponen:

1. **Metadatos (Dgraph)**: `backup(destination: dir)` por la
   GraphQL de administración (`POST /admin`) desde el líder del
   grupo, con la sesión del guardian — las operaciones de admin
   están restringidas a la whitelist declarada, así que se
   ejecuta desde la red de pods (aquí `kubectl exec` al pod del
   Alpha entra en ese rango). El flujo está probado en Compose
   (`deploy/dgraph/README.md`, HSP-177); en este chart hay un
   matiz verificado en la plantilla: el Alpha **no monta volumen
   de backup** y su rootfs es de solo lectura, así que el destino
   práctico es el `emptyDir` de `/tmp` del pod, copiado fuera con
   `kubectl cp` antes de que el pod se recree.
2. **Bytes (bucket de Garage)**: copia por la API S3 del propio
   Garage (p. ej. `aws s3 sync` o `rclone` contra el Service
   expuesto con `kubectl port-forward`), con el par de claves de
   `hodei-s3` en manos del operador. Alternativa equivalente:
   snapshot CSI coordinado de los dos PVC de cada réplica
   (meta+data en el mismo instante). Los snapshots LMDB internos
   de Garage (cada 6 h) **no son una copia**: protegen el motor,
   no sustituyen a esta copia ni a la de Dgraph
   (`operations.md` §8.2).

```bash
# --- Copia de Dgraph (ejemplo; nombres con el release hodei) ---
# Desde un pod efímero del namespace (su IP de pod queda dentro de
# la whitelist ACL) se hace login del guardian (POST /login con
# userid/password; la respuesta trae data.accessJWT) y la mutación
# de backup con la cabecera X-Dgraph-AccessToken. La contraseña se
# lee del Secret a una variable local y no se imprime: es la
# contraseña vigente de `groot`, la rotada en el paso 5 de la
# instalación (con el valor por defecto solo si ese paso quedó
# sin cerrar):
ALPHA_SVC=hodei-hodei-artifacts-dgraph-alpha
GROOT_PW=$(kubectl get secret hodei-dgraph-credentials -n "$NS" \
  -o jsonpath='{.data.password}' | base64 -d)
kubectl run hodei-op -n "$NS" --rm -i --restart=Never \
  --image=curlimages/curl:8.11.1@sha256:c1fe1679c34d9784c1b0d1e5f62ac0a79fca01fb6377cdd33e90473c6f9f9a69 \
  --env="GROOT_PW=$GROOT_PW" --env="ALPHA_SVC=$ALPHA_SVC" -- sh -c '
    TOKEN=$(curl -sS -X POST "http://$ALPHA_SVC:8080/login" \
      -H "Content-Type: application/json" \
      -d "{\"userid\":\"groot\",\"password\":\"$GROOT_PW\"}" \
      | sed -n "s/.*\"accessJWT\":\"\\([^\"]*\\)\".*/\\1/p")
    curl -sS -X POST "http://$ALPHA_SVC:8080/admin" \
      -H "Content-Type: application/json" \
      -H "X-Dgraph-AccessToken: $TOKEN" \
      -d "{\"query\":\"mutation { backup(input: {destination: \\\"/tmp/hodei-backup\\\"}) { response { message code } } }\"}"
  '
unset GROOT_PW
# Copiar el resultado fuera del pod antes de que se recree el Alpha:
kubectl cp -n "$NS" hodei-hodei-artifacts-dgraph-alpha-0:/tmp/hodei-backup /ruta/de-la-copia/dgraph/
```

La mutación en sí es la documentada en `deploy/dgraph/README.md`:

```graphql
mutation { backup(input: {destination: "/tmp/hodei-backup"}) { response { message code } } }
```

y la recuperación, fuera de línea contra un clúster **nuevo**:
`dgraph restore -p <parent> -l <dir>` escribe `p<grupo>` bajo el
directorio destino, y un Alpha fresco apunta `--postings` ahí
directo; si el Zero nuevo no era alcanzable por el proceso de
restauración (p. ej. TLS), los timestamps se asignan a mano con
`GET /assign?num=<restoreVersion>&what=timestamps` en el Zero.
Límite conocido y declarado en `deploy/dgraph/README.md`: el
restore quedó probado funcionalmente contra un clúster nuevo de
un solo Alpha (RF1, que es lo que este chart instala); arrancar
un grupo RF3 nuevo desde postings restaurados con WAL vacíos se
atasca en `hasPeer` — ese escenario **no** está probado y no se
promete aquí.

```bash
# --- Copia del bucket (desde fuera del clúster, vía port-forward) ---
kubectl port-forward -n "$NS" svc/hodei-hodei-artifacts-garage 3900:3900 &
AWS_ACCESS_KEY_ID=<de hodei-s3> AWS_SECRET_ACCESS_KEY=<de hodei-s3> \
  aws --endpoint-url http://127.0.0.1:3900 \
  s3 sync s3://hodei-content/ /ruta/de-la-copia/garage/
kill %1
```

Límites honestos de esta copia:

- **No hay atomicidad entre Dgraph y el bucket**: son dos copias
  secuenciales; una escritura entre ambas puede quedar con
  metadatos sin bytes (o al revés). La ventana se cierra parando
  las escrituras (ventana de mantenimiento: escala la API a 0
  durante la copia) y se comprueba tras restaurar con el `scrub`
  (`GET /api/v1/scrub`, ruta administrativa).
- **Sin PITR**: no hay point-in-time recovery garantizado; la
  granularidad es la de tu copia completa. Copia en caliente
  incremental y programada: no disponibles (`operations.md` §4.3).
- **La restauración es sobre instalación limpia** y no mezcla con
  datos existentes (`operations.md` §5.2): se instala el chart,
  se restaura Dgraph en el Alpha nuevo, se sincroniza el bucket
  de vuelta con la API parada y se arranca.
- **Cifrado en reposo = del PV/clúster** (StorageClass) y de la
  copia = del operador (rotación, retención y cifrado los decide
  el operador, §4.3). La copia **no incluye** configuración ni
  Secretos: `hodei-s3`, `hodei-garage`, `hodei-dgraph-acl` y
  `artifacts-tls` se custodian aparte, cifrados.
- **Ensaya la restauración**: una copia no ensayada es una
  hipótesis. El laboratorio de un nodo (apéndice siguiente) sirve
  para practicar el procedimiento completo antes de necesitarlo.

### Troubleshooting de arranque

Cada caso: síntoma, diagnóstico con comando, salida esperada y
acción. Los nombres llevan el release de los ejemplos (`hodei`).

**Alpha inalcanzable** (la API no llega a Ready o reinicia; en logs,
errores de conexión a `…-dgraph-alpha:9080`).

- Diagnóstico: `kubectl get pods -n "$NS"` (¿el Alpha está
  `Running`/`Ready`?), `kubectl logs -n "$NS" sts/hodei-hodei-artifacts-dgraph-alpha --tail=100`,
  y desde la red de pods:
  `kubectl run hodei-op -n "$NS" --rm -i --restart=Never --image=curlimages/curl:8.11.1 -- sh -c 'getent hosts hodei-hodei-artifacts-dgraph-alpha; curl -sS http://hodei-hodei-artifacts-dgraph-alpha:8080/health'`.
  Esperado con todo sano: el Service resuelve y `/health`
  responde en el Alpha.
- Acción: si el Alpha no está Ready, manda su log (ACL, WAL o
  volumen); si el Alpha está Ready pero la API no se conecta,
  sospecha de la whitelist: la IP del pod de la API debe estar en
  `dgraph.securityWhitelist` (login del guardian rechazado sin
  causa visible). Corrige el rango en tu copia de valores y
  `helm upgrade`; el login se reintenta al reiniciar el pod.

**S3/Garage responde 403** (errores de credenciales en la API o el
init container `garage-bootstrap` falla en la etapa
`bucket/key bootstrap`).

- Diagnóstico: `kubectl logs -n "$NS" deploy/hodei-hodei-artifacts -c garage-bootstrap --tail=100`;
  la etapa nombra el paso (`GetKeyInfo`, `ImportKey`,
  `AllowBucketKey`…). Confirma que `hodei-s3` existe con las dos
  claves: `kubectl get secret hodei-s3 -n "$NS" -o jsonpath='{.data}' | python3 -c "import json,sys; print(sorted(json.load(sys.stdin)))"`
  (imprime solo nombres de clave, nunca valores).
- Acción: el par se importa **una vez** en el primer arranque y
  Garage no admite recrear un id ya usado ni cambiar su secreto:
  si cambiaste `secret-access-key` en el Secret, el cluster sigue
  esperando el secreto original. La corrección es volver al par
  importado (o, en laboratorio, desinstalar limpio con sus claims
  y empezar de cero). Si el id no cumple `GK`+24 hex, el `ImportKey`
  lo rechaza con su propio motivo en el log de la etapa.

**Errores TLS/X509**.

- Ingress: `openssl s_client -connect "$HOST:443" -servername "$HOST" </dev/null 2>/dev/null | grep -E 'subject=|issuer='`.
  Esperado: `subject` con el host declarado y una cadena que la
  máquina del operador valida sin `-k`/`--insecure`. Si el
  certificado es de otro nombre o autofirmado no reconocido,
  renueva `artifacts-tls` con el correcto (o usa cert-manager).
- Hacia Dgraph: en esta topología no debe ocurrir (TLS apagado
  contra el Alpha interno). Si ves en logs de la API un
  `the TLS material at '…' could not be read` o un PEM inválido,
  es que `graph.tls.enabled` quedó activo sin su CA: vuelve a
  `values-production.yaml` o declara el ConfigMap con la clave
  `ca.crt` del apartado «TLS hacia Dgraph» si el Alpha es externo.

**Ingress sin ruta ni certificado** (`kubectl get ingress -n "$NS"`
con `ADDRESS` vacío, o `curl` da 404/timeout en el host).

- Diagnóstico: `kubectl describe ingress -n "$NS"` (clase,
  backend y eventos del controlador),
  `kubectl get endpoints -n "$NS"` (el Service de la API debe
  tener endpoints), y forzando la ruta sin depender de DNS:
  `curl -vk --resolve "$HOST:443:<IP-del-ingress>" "https://$HOST/health/ready"`.
  Esperado: con la IP correcta, responde la API (aunque el
  certificado pueda ser el del laboratorio). Con DNS ya propagado,
  deja de hacer falta `--resolve`.
- Acción: clase equivocada o ausente → declara
  `ingress.className` con el nombre real de tu controlador en tu
  copia de valores; sin endpoints → la API no está Ready (mira
  Alpha/S3 arriba); certificado del controlador por defecto →
  falta poblar `artifacts-tls` (o cert-manager sin emitir: revisa
  sus eventos en el namespace).

**Secreto opcional JWT/firmante ausente (silencio conocido)**.

- Síntoma: todo arranca, pero las superficies que exigen JWT o
  firma de metadatos fallan/cierran sin error de arranque. La
  plantilla declara la referencia del firmante con
  `optional: true`: si falta la clave, el pod arranca igual y la
  variable simplemente no llega. La del JWT ni siquiera se
  renderiza sin el bundle `security` completo (los cuatro values):
  un secreto JWT suelto hacía rechazar el arranque al validador
  del producto, así que la plantilla lo retiene hasta que el
  bundle se declara entero (falla del render si es parcial).
- Diagnóstico sin imprimir valores:
  `kubectl exec -n "$NS" deploy/hodei-hodei-artifacts -c api -- printenv | cut -d= -f1 | grep -E 'AUTH_JWT|SIGNER'`
  (esperado: `HODEI_METADATA_SIGNER_ARMOR` presente siempre que
  la clave exista; `HODEI_SECURITY__AUTH_JWT_SECRET` solo con el
  bundle declarado) y
  `kubectl get secret hodei-runtime -n "$NS" -o jsonpath='{.data}'` con
  el mismo truco de nombres de clave del caso 403.
- Acción: completa `hodei-runtime` con `metadata-signer-armor`
  (armadura OpenPGP real de clave secreta sin passphrase, no un
  random: un contenido inválido aborta el arranque) y reinicia
  los pods (`kubectl rollout restart deploy/…`): las variables
  de entorno solo se inyectan al crear el contenedor. Para la
  superficie JWT, además, declara el bundle `security` completo
  en tus valores y pon los ficheros de política y esquema en las
  rutas declaradas: los renderiza y monta el chart con
  `security.authorizationBundle` (HSP-533.1) o los montas tú con
  `extraVolumes`/`extraVolumeMounts`.

**Multi-Attach / `FailedAttachVolume` en claims RWO** (pod en
`ContainerCreating` tras perder un nodo, con eventos de
multi-attach o de volumen ya montado en otro nodo).

- Diagnóstico: `kubectl describe pod -n "$NS" <pod>` → eventos
  `FailedAttachVolume`/`Multi-Attach error`. Esperado tras
  recuperar el nodo o retirar el pod viejo: el evento desaparece
  y el volumen se monta en el nuevo pod.
- Acción: RWO fija el volumen a **un** nodo, no excluye
  escritores por sí solo; termina por completo el pod viejo
  (y su `Terminating` persistente con el procedimiento de tu CSI)
  antes de forzar el remontaje en otro nodo. Nunca escales el
  StatefulSet para «saltar» el attach: dos montajes del mismo
  claim RWO son la corrupción que se quiere evitar.

**`ErrImagePull`/`ImagePullBackOff` de la API** (Garage/Dgraph sí
arrancan: sus imágenes son públicas).

- Diagnóstico: `kubectl describe pod -n "$NS" <pod-api>` →
  evento de pull contra `ghcr.io`. Esperado: sin error cuando
  `hodei-image-pull` existe en el namespace y su token tiene
  `read:packages` (el paquete es privado).
- Acción: recrea el Secret (sección de secretos) y borra el pod
  (`kubectl delete pod …`): el kubelet no reintenta un pull
  fallido hasta el backoff siguiente, y recrearlo aplica al
  momento.

### Apéndice: laboratorio `hodei-lab` (un nodo, microk8s) para DPL-04

Desviaciones **exactas** respecto a `values-production.yaml` para
probar la instalación en un único nodo microk8s, sin tocar el
fichero de producción. Todo lo demás (los siete Secretos, el
digest, Dgraph en el clúster, la retención `Retain`) se queda
igual.

**1. Garage `lean` en lugar de `balanced`.** Con réplicas > 1 el
chart renderiza bajo `balanced` una anti-afinidad de pod
**obligatoria** sobre `kubernetes.io/hostname` y una dispersión
`DoNotSchedule` (`templates/garage.yaml`): en un solo nodo los dos
pods de Garage no agendan nunca y quedan `Pending` en conjunto.
El perfil `lean` es exactamente la topología de laboratorio:
1 réplica, `replicationFactor` 1, sin anti-afinidad, sin
dispersión y sin PDB — y no anuncia HA.

**2. StorageClass del nodo.** Microk8s aprovisiona por defecto
con su clase `hostpath` (verifícala, no la supongas): se fija
explícitamente en los cuatro roles para no depender de cuál
marque el clúster como default. La retención sigue `Retain`
(los PV de hostpath viven en disco local del nodo; al borrar un
claim, su PV `Released` conserva los datos hasta limpiarlos, igual
que en producción).

**3. Host resoluble desde esta máquina.** El mecanismo verificado
en esta máquina el 2026-12-16 —sin desplegar nada— es **nip.io**
sobre loopback: `getent hosts artifacts.127-0-0-1.nip.io`
respondió `127.0.0.1` con rc=0 (y `socket.gethostbyname_ex` lo
corroboró), mientras que el placeholder `artifacts.example.com`
no resuelve (rc=2). No requiere editar `/etc/hosts` ni servidor
DNS local; sí requiere que la máquina resuelva DNS público, como
aquí. Esto prueba la **resolución**, no el encaminado del Ingress
de microk8s hasta el pod: eso lo prueba DPL-04 en vivo. En este
momento `microk8s` ni siquiera está instalado en esta máquina
(`microk8s: orden no encontrada`, sin contexto kubeconfig): el
apéndice es la receta lista para el nodo de laboratorio, no una
instalación ejecutada. (Nota de DPL-04: la receta se ejecutó
contra el clúster `hodei-lab` desde la estación de trabajo, con
el operador fuera del nodo; la resolución nip.io a loopback no
alcanzaba allí el puerto 443 y el humo se hizo por el NodePort
del controlador, como documenta el paso 4 de abajo.) Por eso el
`publicBaseUrl` del laboratorio lleva ese NodePort efectivo
(`https://$HOST_LAB:$NP`): es el origen que la consola anuncia en
«Connect client» y el que las URL copiadas deben resolver tal
cual; sin puerto apuntarían al 443, que desde fuera del nodo no
alcanza el Ingress. El perfil versionado
`values-production-lab.yaml` declara ese mismo origen con puerto
(`https://artifacts.127-0-0-1.nip.io:30349`), así que una
reinstalación desde el repo anuncia el mismo destino que este
apéndice; los requisitos para usarlo desde la estación del cliente
están en la subsección siguiente.

**4. Resto igual a producción, a propósito**: API con 2 réplicas
(su anti-afinidad es preferida: agenda en un nodo), Dgraph del
chart con 1 Alpha, y `dgraph.securityWhitelist` con el CIDR de
pods real de microk8s (derivado en el paso 2, no el placeholder).

Comandos listos para DPL-04:

```bash
export NS=hodei-artifacts
export HOST_LAB=artifacts.127-0-0-1.nip.io

# 0) El nodo: addons y kubeconfig habitual de microk8s.
microk8s enable dns ingress hostpath-storage
microk8s config > ~/.kube/config

# 1) Derivar clase por defecto y CIDR de pods reales del nodo:
SC=$(kubectl get sc -o jsonpath='{.items[?(@.metadata.annotations.storageclass\.kubernetes\.io/is-default-class=="true")].metadata.name}')
PODCIDR=$(kubectl get nodes -o jsonpath='{.items[0].spec.podCIDR}')
# Con Calico como CNI spec.podCIDR viene vacío (verificado en
# hodei-lab en DPL-04): la red de pods es el CIDR del IPPool.
[ -z "$PODCIDR" ] && PODCIDR=$(kubectl get ippools.crd.projectcalico.org default-ipv4-ippool -o jsonpath='{.spec.cidr}')
echo "SC=$SC PODCIDR=$PODCIDR"   # en microk8s la SC suele llamarse microk8s-hostpath
# NodePort `websecure` efectivo del controlador (el Service de
# traefik ya existe: es del addon de ingress del paso 0, no de este
# chart). Va en el publicBaseUrl (paso 3) para que el origen que la
# consola anuncia —Connect client— sea el que resuelve desde fuera.
NP=$(kubectl get svc -n traefik traefik \
  -o jsonpath='{.spec.ports[?(@.name=="websecure")].nodePort}')
echo "NP=$NP"

# 2) Secretos: los mismos seis de la sección de producción
#    (hodei-image-pull, hodei-s3, hodei-garage, hodei-dgraph-acl,
#    hodei-dgraph-credentials, hodei-runtime) con openssl —salvo
#    la contraseña ACL, que nace con el valor por defecto de
#    Dgraph y se rota igual que en producción (pasos 4 y 5)—,
#    más el séptimo, el TLS autofirmado del laboratorio para el
#    host nip.io:
openssl req -x509 -newkey rsa:2048 -nodes \
  -keyout /tmp/hodei-lab.key -out /tmp/hodei-lab.crt -days 365 \
  -subj "/CN=$HOST_LAB" -addext "subjectAltName=DNS:$HOST_LAB"
kubectl create secret tls artifacts-tls -n "$NS" \
  --cert=/tmp/hodei-lab.crt --key=/tmp/hodei-lab.key
rm -f /tmp/hodei-lab.key /tmp/hodei-lab.crt

# 3) Fichero de laboratorio: heredoc con las desviaciones exactas.
cat > /tmp/values-lab.yaml <<EOF
storageBinding:
  profile: lean
  redundancy:
    storeReplicas: 1
garage:
  replicas: 1
  replicationFactor: 1
  persistence:
    meta: {storageClass: "$SC"}
    data: {storageClass: "$SC"}
dgraph:
  securityWhitelist: "$PODCIDR"
  alpha:
    persistence: {storageClass: "$SC"}
  zero:
    persistence: {storageClass: "$SC"}
config:
  publicBaseUrl: "https://$HOST_LAB:$NP"
ingress:
  hosts:
    - host: "$HOST_LAB"
      path: /
      pathType: Prefix
  tls:
    - hosts: ["$HOST_LAB"]
      secretName: artifacts-tls
EOF

# 4) Render, instalación y humo del laboratorio:
helm lint charts/hodei-artifacts \
  -f charts/hodei-artifacts/values-production.yaml -f /tmp/values-lab.yaml
helm install hodei charts/hodei-artifacts -n "$NS" --create-namespace \
  -f charts/hodei-artifacts/values-production.yaml -f /tmp/values-lab.yaml \
  --wait --timeout 20m
kubectl rollout status deploy/hodei-hodei-artifacts -n "$NS" --timeout=300s
# Humo por el NodePort efectivo ($NP, ya en el publicBaseUrl),
# forzando la resolución del host a la IP del nodo: es la misma
# ruta de Ingress (mismo host, SNI y certificado); solo cambia el
# puerto de entrada respecto al 443 (ver la nota siguiente).
NODEIP=$(kubectl get nodes -o jsonpath='{.items[0].status.addresses[?(@.type=="InternalIP")].address}')
curl -kfsS --resolve "$HOST_LAB:$NP:$NODEIP" "https://$HOST_LAB:$NP/health/ready"   # -k: certificado autofirmado de laboratorio
curl -kfsS --resolve "$HOST_LAB:$NP:$NODEIP" "https://$HOST_LAB:$NP/api-docs/openapi.json" \
  | python3 -c "import json,sys; print(json.load(sys.stdin)['info']['version'])"
# esperado: 1.0.0
```

Si el Ingress sale sin `ADDRESS` (el `Service` del controlador es
`LoadBalancer` sin IP externa — el caso de `hodei-lab`, verificado
en DPL-04) y el operador no está en el propio nodo, el puerto 443
no alcanza: por eso arriba el humo —y el `publicBaseUrl`— van por
el NodePort `websecure` del controlador (`$NP`, derivado antes de
instalar), forzando la resolución del host a la IP del nodo. Es
la misma ruta de Ingress (mismo host, mismo SNI, mismo certificado
del Secret); solo cambia el puerto de entrada. Con el puerto en
el `publicBaseUrl`, los fragmentos de «Connect client» copian una
URL que funciona tal cual desde fuera del nodo; sin él, copiarían
el origen sin puerto y no resolverían.

#### Desde la estación del cliente: origen publicado, túnel y diagnóstico por fases

Hay dos orígenes que no hay que confundir:

| Origen | Ejemplo | Para quién vale |
| --- | --- | --- |
| **Publicado efectivo** (el que anuncian las recetas) | `https://artifacts.127-0-0-1.nip.io:30349` | Cualquier estación que cumpla los requisitos de abajo; es la dirección que se comparte |
| **Túnel local** (comodidad del operador en este equipo) | `http://127.0.0.1:<puerto-local>` vía `ssh -L` | Solo este equipo; nunca se comparte ni se anuncia como destino |

Cuando la consola se abre por el túnel, el diálogo «Connect client»
mantiene el origen publicado configurado (con su puerto explícito) y
lo explica en pantalla: el destino de la receta no cambia porque
cambie el origen del navegador. Tampoco se convierte `localhost` en
dirección compartida: sin origen publicado configurado, la receta
solo puede anunciar el origen del navegador, y ese aviso es la señal
de que falta declarar `publicBaseUrl`, no de que haya que copiar el
túnel a otro equipo.

Requisitos de la estación del cliente (todos declarados, ninguno
implícito):

1. **Resolución.** `artifacts.127-0-0-1.nip.io` resuelve por nip.io a
   `127.0.0.1`. Desde la estación eso es *su propio* loopback, así que
   hace falta una de dos vías: un túnel que reenvíe el puerto local
   30349 al NodePort del nodo
   (`ssh -L 30349:<ip-del-nodo>:30349 …`), o una entrada en
   `/etc/hosts` que fije el host a la IP del nodo y alcance directo a
   su NodePort. Sin una de las dos, la petición ni siquiera sale de
   la estación.
2. **Conexión.** El puerto 30349 del nodo debe ser alcanzable desde
   la estación (red y cortafuegos del laboratorio). El 443 no sirve
   fuera del nodo en este clúster: por eso el puerto forma parte del
   origen publicado de laboratorio, y solo de él — producción y
   staging siguen sin puerto porque su Ingress sí responde en 443.
3. **Confianza TLS.** El certificado del laboratorio es autofirmado
   (`artifacts-tls`, SAN para el host nip.io). La estación debe
   confiar en él de verdad: exporta `tls.crt` desde el Secret
   (`kubectl get secret artifacts-tls -n "$NS" -o
   jsonpath='{.data.tls.crt}' | base64 -d > hodei-lab.crt`), instálalo
   en el almacén de confianza de la estación o úsalo con
   `curl --cacert hodei-lab.crt`. Verificar una receta con `-k` /
   `--insecure` no cuenta como verificación: enmascara exactamente
   la fase que se quiere comprobar. En el navegador, el aviso con el
   certificado autofirmado es esperado hasta importar ese certificado.

Recorrido de aceptación desde la estación (receta Raw de
«Connect client», repositorio `ux-acceptance`): abre la consola por
la dirección publicada, copia el paso de descarga y sustituye solo
los parámetros previstos (`<path>`, `<file>` y el entorno
`${HODEI_TOKEN}`, que el operador facilita sin imprimirlo):

```bash
export HODEI_TOKEN="…"   # lo facilita el operador; no se imprime ni se pega en el comando
curl -fsSL -H "Authorization: Bearer ${HODEI_TOKEN}" \
  "https://artifacts.127-0-0-1.nip.io:30349/repository/ux-acceptance/<path>" \
  -o <file>              # con el certificado del laboratorio: --cacert hodei-lab.crt
sha256sum <file>       # debe coincidir con el SHA-256 de la subida/consola
```

Si algo falla, la evidencia se recoge por fases, en este orden —
cada fase que pasa descarta las anteriores como causa:

| Fase | Comando (lectura) | Si falla ahí |
| --- | --- | --- |
| Resolución | `getent hosts artifacts.127-0-0-1.nip.io` | Sin respuesta: DNS sin salida o host fijado a otra IP |
| Conexión | `curl -v --max-time 5 -o /dev/null "https://artifacts.127-0-0-1.nip.io:30349/health/ready"` | `Could not connect` / `Connection refused`: falta la vía de la estación (túnel o alcance al 30349); en el laboratorio sin túnel, 127.0.0.1 es la propia estación |
| TLS | `openssl s_client -connect artifacts.127-0-0-1.nip.io:30349 -servername artifacts.127-0-0-1.nip.io </dev/null` | `Verify return code` distinto de 0 o SAN que no cubre el host: la estación no confía en el certificado del laboratorio (nunca «arreglar» con `-k`) |
| HTTP | `curl -sS -o /dev/null -w '%{http_code}\n' "https://artifacts.127-0-0-1.nip.io:30349/health/ready"` | Distinto de `200`: la red y el TLS están bien; el fallo es del servicio (revisa pods y `kubectl logs`) |

Notas del laboratorio: el aviso del navegador con el certificado
autofirmado es esperado (es de laboratorio; en producción manda
el certificado del operador o cert-manager). `hostpath-storage`
deja los datos en el disco del nodo: el laboratorio vale para
ensayar instalación, copia/restauración y troubleshooting, no
para ensayar fallos de nodo ni HA, que un solo nodo no puede
ofrecer.

## Verificación

```bash
scripts/test-helm-chart.sh   # lint, contratos de manifiestos, empaquetado reproducible,
                             # perfil graph con Dgraph y Garage, y bootstrap contra un doble de la API
```

`helm package` solo es reproducible con `SOURCE_DATE_EPOCH`: sin ella el
archivo incrusta la fecha de modificación de cada fichero y dos copias del
mismo chart dan hashes distintos (comprobado con Helm v4.3.2). El script lo
verifica comparando el sha256 de dos copias con fechas distintas. Lo ejecuta
`scripts/test-affected.sh` cuando cambia `charts/**` (gate `helm-chart`; sale
con 77, es decir `NOT_RUN`, si falta `helm`, `yq`, `python3` o `curl`).

El script solo renderiza: no necesita clúster. El `bootstrap.sh` del Job de
Garage se ejecuta contra un doble local de la API de administración v2
(`scripts/garage-admin-double.py`): comprueba la idempotencia y los 404 y 5xx,
pero no contra un Garage real. Contra un Garage real se ejercitó en vivo en
el laboratorio de DPL-04 (layout, bucket e importación de clave, y la
reinstalación idempotente sin reescribirlos), igual que los StatefulSets de
Dgraph; el perfil balanced de producción sigue sin prueba en clúster real, y
las versiones de imagen son etiquetas, no resúmenes verificados, salvo Dgraph
(el de `deploy/dgraph/compose.yaml`).
