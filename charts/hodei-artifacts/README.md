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
  restart sobre un claim, ni se declara como instalada.
- **Superficies cerradas hasta F3 (HSP-314):** la investigación, los hechos de
  riesgo y el reactor de CVE no tienen cableado sobre Dgraph y siguen cerrados
  en este perfil.

El servicio **no termina TLS** (`src/main.rs` sirve HTTP en claro). Termina TLS
en el Ingress o en el balanceador y define `config.publicBaseUrl` con
esquema `https`.

## Qué renderiza

- **API**: sin estado, sin PVC bajo las autoridades S3; **no** se renderiza
  `PodDisruptionBudget` (la plantilla `pdb.yaml` está vacía y la clave `pdb`
  de `values.yaml` no tiene consumo en las plantillas). La estrategia de
  rollout la decide el contrato de almacenamiento:
  `RollingUpdate` (con `maxUnavailable` 0 y `maxSurge` 1) para S3, `Recreate`
  bajo la autoridad filesystem (perfil Nano, HSP-407). Corre como no-root
  (UID/GID y `fsGroup` 10001, el de la imagen), con `readOnlyRootFilesystem`,
  sin capacidades y con `seccomp` `RuntimeDefault`. Las sondas son
  `/health/live` (arranque y vida) y `/health/ready` (disponibilidad, que
  depende del Alpha y de S3).
- **Dgraph** (opcional, `dgraph.enabled`): Zero/Alpha como StatefulSets con PVC
  `RWO` y ACL con el secreto HMAC de un Secret existente. Overlay:
  `values-graph.yaml`.
- **Garage** (opcional, `garage.enabled`): un StatefulSet con **dos
  `volumeClaimTemplates` RWO separados** por réplica (`meta`, pensado para SSD
  de baja latencia, y `data`, para capacidad) y un Job de arranque idempotente
  (layout, bucket e importación de clave desde un Secret mediante la API de
  administración v2 de Garage).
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
| `balanced` | `garage` | Redundancia declarada = `garage.replicationFactor` |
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
  renombrado atómico dentro del mismo volumen; el chart solo renderiza
  `HODEI_CONTENT__CAS_PATH` (la única variable del camino que el producto
  lee). No separamos CAS y staging en montajes distintos: no hay variables
  de producto para hacerlo y un staging fuera del CAS rompería el renombrado
  atómico. (El spool dedicado es trabajo de HSP-403: no depende de esta
  lane.)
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

## Uso

```bash
# Alpha propio (TLS declarado) y S3 propio
helm install hodei charts/hodei-artifacts \
  --set graph.endpoint=alpha.example.com:9080 \
  --set graph.credentials.existingSecret=hodei-dgraph-credentials \
  --set s3.existingSecret=hodei-s3 --set s3.endpoint=s3.example.com
# Dgraph dentro del clúster
helm install hodei charts/hodei-artifacts -f charts/hodei-artifacts/values-graph.yaml
# S3 externo declarado como contrato (perfil external, familia aws)
helm install hodei charts/hodei-artifacts -f charts/hodei-artifacts/fixtures/profile-external.yaml
# Garage gestionado ligero (perfil lean, un solo factor de replicación)
helm install hodei charts/hodei-artifacts -f charts/hodei-artifacts/fixtures/profile-lean.yaml
SOURCE_DATE_EPOCH=1700000000 helm package charts/hodei-artifacts            # reproducible
```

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
