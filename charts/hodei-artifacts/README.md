# Chart de Helm de hodei-artifacts

Despliega `hodei-artifacts-api` en Kubernetes sobre el **perfil de grafo**
(`RUN_MODE=dgraph`, HSP-314 F2): un Alpha de Dgraph es la autoridad única de los
metadatos y los bytes viven en S3. Las variables siguen
[`config/dgraph.toml`](../../config/dgraph.toml),
[`src/config.rs`](../../src/config.rs) y
[`docs/community/configuration.md`](../../docs/community/configuration.md).
Si algo de aquí discrepa del código, manda el código.

## Estado honesto

- Los perfiles `standalone` y `rocksdb-garage` **se retiraron**: la imagen ya no
  lleva el motor embebido (RocksDB), así que `helm template` falla con un
  mensaje que remite al perfil `graph`.
- El perfil `graph` (`values.yaml`, por defecto) renderiza una API sin estado
  (`replicaCount >= 1`, `RollingUpdate`, sin PVC) que
  llega al Alpha por `graph.endpoint` o, con `dgraph.enabled`, al Alpha del
  propio chart. La contraseña ACL de la cuenta de servicio se referencia desde
  un Secret (`graph.credentials.existingSecret`): el chart nunca la renderiza.
- **Sin probar en vivo:** el chart solo se renderiza (`scripts/test-helm-chart.sh`);
  no se ha desplegado en un clúster real. Lo que sí está probado con Dgraph y S3
  reales es el binario y la imagen en perfil de grafo (`hsp237`, `hsp308`).
  El perfil Nano (HSP-407) está en el mismo caso: el render y sus fixtures
  inválidos están probados; **no se ha ejecutado** una instalación real con
  restart sobre un claim, ni se declara como instalada. Las topologías Lean y
  Balanced de Garage (HSP-408) tampoco salen del render y del doble de la API
  de administración: sin despliegue en vivo, sin prometer HA operada.
- **Superficies cerradas hasta F3 (HSP-314):** la investigación, los hechos de
  riesgo y el reactor de CVE no tienen cableado sobre Dgraph y siguen cerrados
  en este perfil.

El servicio **no termina TLS** (`src/main.rs` sirve HTTP en claro). Termina TLS
en el Ingress o en el balanceador y define `config.publicBaseUrl` con
esquema `https`.

## Qué renderiza

- **API**: sin estado, sin PVC bajo las autoridades S3; **no** se renderiza
  `PodDisruptionBudget` para la API (HSP-407): el único PDB del chart es el
  del StatefulSet de Garage (`garage.pdb`, HSP-408). La clave raíz `pdb`,
  que nunca tuvo consumo en las plantillas, se retiró con HSP-408. La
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
  `emptyDir` en `/tmp`); sin probar en vivo todavía (DPL-04).
- **NetworkPolicy** (opcional, `networkPolicy.enabled: false` por defecto,
  HSP-493.2): al activarla se renderiza una política `default-deny` por
  componente presente (API, Dgraph si está habilitado, Garage si está
  gestionado) con los allows mínimos del cableado real (puerto de la API,
  Alpha gRPC, Garage S3/admin, mallas internas y DNS). **Necesita un CNI
  que haga cumplir NetworkPolicy** (Calico, Cilium…); sin él, las políticas
  son inertes. Los extremos externos declarados abren solo su puerto
  declarado, y `networkPolicy.additional{Ingress,Egress}` es la vía para
  lo no derivable (p. ej. los endpoints por defecto de AWS).
- **Observabilidad** (opcional, HSP-493.2): `service.annotations` se
  renderiza en el Service cuando se declara (por defecto, nada cambia).
  No hay `ServiceMonitor`: el único endpoint de métricas,
  `/api/v1/metrics`, devuelve un snapshot JSON (`Snapshot` en
  `src/handlers/metrics.rs`) tras autenticación administrativa (JWT
  Bearer más permiso Cedar), no el formato de exposición de Prometheus,
  así que un scrape estándar fallaría al parsear. Todavía no existe un
  endpoint Prometheus scrapeable; el monitor volverá cuando exista.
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
  `fixtures/invalid-filesystem-strategy-override.yaml`). El chart no
  renderiza ningún HPA y no debe conectársele uno: `replicaCount` mayor que
  1 ya falla desde el contrato de HSP-404.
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
`secrets.existingSecret` aporta, opcionalmente, `HODEI_SECURITY__AUTH_JWT_SECRET`
y `HODEI_METADATA_SIGNER_ARMOR`.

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
pero no contra un Garage real. No hay prueba contra un clúster real; el Job
(imagen `curlimages/curl`) y los StatefulSets de Dgraph están sin probar en vivo, y
las versiones de imagen son etiquetas, no resúmenes verificados, salvo Dgraph
(el de `deploy/dgraph/compose.yaml`).
