# Contrato S3 del almacén de contenido — capacidades declaradas

> HSP-402 (LST-05A). Declaración fechada el **2026-12-10**. La fuente de
> verdad ejecutable de esta matriz es `hodei_hub_s3::capabilities`; las
> sondas que miden el banco viven en `crates/hodei-hub-s3/tests/hsp402_s3_capabilities.rs`
> y el informe de cada ejecución se escribe en `target/uat/hsp402-s3-capabilities.md`.

## La regla: nada se envía ni se cree sin acreditación

`head_bucket` —el chequeo de arranque y de *readiness*— solo demuestra
**acceso**: que las credenciales llegan y que el *bucket* existe. No dice
si el backend honra una escritura condicional, un borrado con `If-Match`,
un rango o la metadatos del sello. Por eso el almacén S3 de Hodei no
asume **nada** de lo que el backend no haya acreditado por una de estas
dos vías:

- **`documented`**: la documentación del propio backend lo declara para la
  versión fijada por el perfil.
- **`observed`**: una suite de este workspace lo midió contra el banco
  fijado (versión o *digest* nombrado en la fuente).

Y dos estados que nunca acreditan:

- **`unsupported`**: medido o documentado como NO honrado; nunca se envía.
- **`unknown`**: sin auditar. **No es `false` y no es un pase**: la tienda
  toma el camino conservador en esa operación y el arranque lo informa.

Una operación condicional (optimizada o destructiva) solo se habilita con
la garantía suficiente de la familia declarada. Un backend que *acepta y
ignora* una precondición es invisible para un cliente que la envía: la
única defensa es no enviarla sin acreditación, y el camino conservador
verifica el destino después de escribir en lugar de creerse el éxito.

## La matriz declarada (operación × familia, estado)

| Operación | aws | garage | rustfs | seaweedfs | ceph | localstack | unknown |
|---|---|---|---|---|---|---|---|
| Escritura condicional (`If-None-Match` en PutObject) | documented | unknown | observed | unknown | unknown | observed | unknown |
| Complete condicional (`If-None-Match` en CompleteMultipartUpload) | documented | unknown | unknown | unknown | unknown | observed | unknown |
| Copia condicional de destino (`If-None-Match` en CopyObject) | documented | unknown | unknown | unknown | unknown | observed | unknown |
| Condición de origen (`copy-source-if-match`) | documented | unknown | observed | unknown | unknown | observed | unknown |
| Borrado condicional (`If-Match` en DeleteObject) | documented | unknown | observed | unknown | unknown | **unsupported** | unknown |
| Reanudación *multipart* (ListParts) | documented | documented | observed | unknown | unknown | observed | unknown |
| Rango (`Range` en GetObject) | documented | unknown | observed | unknown | unknown | observed | unknown |
| *Checksum* de partes (`Content-MD5`) | documented | unknown | observed | unknown | unknown | observed | unknown |
| Sello del *digest* (metadatos `hodei-sha256`) | documented | unknown | observed | unknown | unknown | observed | unknown |
| Marcador de versión (ETag por versión) | documented | unknown | observed | unknown | unknown | observed | unknown |

Fuentes y fecha de cada familia:

- **`aws`** — documentación de AWS S3: escrituras condicionales con
  `If-None-Match` y `If-Match` en PutObject, CompleteMultipartUpload y
  CopyObject; `If-Match` en DeleteObject (412 por desacuerdo y 409
  `Conflict` para escritores concurrentes). Consultado el 2026-12-06.
- **`garage`** — página de compatibilidad S3 de Garage v2 (rama
  `main-v2`): los siete extremos *multipart* implementados (ListParts
  incluido); versionado y Object Lock **ausentes**, y por eso **no se
  prometen**; los encabezados condicionales no están declarados en la
  página consultada: quedan `unknown` hasta que una sonda o el fabricante
  los acredite. Consultado el 2026-12-06.
- **`rustfs`** — batería HSP-139 (`hsp139_rustfs_conformance`) contra
  `rustfs/rustfs` fijado por *digest* `0dff1515`. **Hallazgo medido el
  2026-12-10**: el banco **honra la condición** en las tres operaciones
  de la familia condicional del recolector —el borrado con `If-Match` y
  la copia con `copy-source-if-match` **rechazan con 412** una marca que
  no es la del objeto (y no tocan nada), y con la marca propia borran y
  copian— y el **ETag sirve como marca de versión**: existe, es estable
  para los mismos bytes y cambia cuando cambian los bytes. Lo que la
  batería no midió queda `unknown`.
- **`seaweedfs`**, **`ceph`** — sin auditoría en esta declaración:
  `unknown` no es falso ni es un pase.
- **`localstack`** — baterías HSP-116/HSP-139 y las sondas HSP-402 contra
  `localstack/localstack:4.14`. **Hallazgo medido el 2026-12-06**: el
  banco **no honra `If-Match` en DeleteObject** (acepta el borrado
  condicional y borra sin verificar la versión). Por eso está declarado
  `unsupported` y el recolector **se limita** contra este banco en lugar
  de creerse un `Applied` que nadie puede probar.
- **`unknown`** (perfil por defecto) — nada acreditado; todo conservador.

## El camino conservador, operación por operación

| Operación no acreditada | Qué hace la tienda |
|---|---|
| Escritura condicional | PUT simple sin condición; en un CAS la clave es el *digest* del contenido y lo que no cuadra se repara (criterio *settle*); **no se acredita** *create-if-absent*. |
| Complete condicional | Complete sin condición; el destino se **verifica** después y se repara si no es el contenido. |
| Copia condicional de destino | Copia sin condición; el destino se **verifica** después. |
| Condición de origen | Cuarentena sin soltar la clave original: copia sin condición al nombre de cuarentena y veredicto honesto `NotApplied`. |
| Borrado condicional | `supports_conditional_delete = false`: el recolector se limita (condicional → cuarentena → rechazo); el borrado condicional devuelve `NotApplied` sin tocar nada. |
| Reanudación *multipart* | El *resume* falla cerrado **nombrando la capacidad**; la subida se rehace. |
| Rango | Lectura completa y troceado en proceso; mismos veredictos de longitud. |
| *Checksum* | No se envía `Content-MD5`; la integridad la decide el *digest* del *commit*. |
| Sello del *digest* | El sello `hodei-sha256` no se fía: el preexistente se lee (hasta el techo de verificación) o se repara. |
| Marcador de versión | `head_marker` falla cerrado nombrando la capacidad; el recolector no condiciona a ciegas. |

## Familias de error: 409 y 412 son una; el *timeout* no

Cuando la operación condicional **sí** está acreditada y el servidor se
niega, la tienda distingue tres cosas:

- **412 `PreconditionFailed`** y **409 `Conflict`** — la familia de la
  precondición («la clave no está libre», incluido el escritor
  concurrente que AWS documenta). Se resuelve por el criterio honesto:
  se verifica el preexistente (sello acreditado, o lectura) y lo que no
  cuadra se repara. Nunca un reintento a ciegas de una publicación
  ambigua.
- ***Timeout*** — resultado **ambiguo**: no se trata como rechazo ni
  como éxito; no se vuelve a publicar a ciegas.
- ***ACK* perdido** — el reintento del llamador converge por la
  condición acreditada (o por el camino conservador); es el mismo diseño
  que mide `ac1_lost_ack_retry`.

## Cómo se declara la familia en la configuración

```toml
[content]
backend = "s3"

[content.s3]
bucket = "hodei-content"
endpoint = "127.0.0.1:4566"   # solo para almacenes que no son AWS
profile = "garage"             # aws | garage | rustfs | seaweedfs | ceph | localstack | unknown
```

- `content.s3.profile` ausente equivale a `unknown`: camino conservador
  para todo. No rompe ninguna configuración existente.
- Un nombre fuera del conjunto se **rechaza** al validar: un perfil
  incompatible es explícito, nunca adivinado.
- En el arranque, el servicio **informa** los límites del perfil: qué
  operaciones no están acreditadas y en qué camino conservador corre la
  tienda. Sin sondas mutantes contra el *bucket* productivo: la
  acreditación la dan la documentación y las suites contra bancos
  dedicados, nunca una escritura de prueba al arrancar.

## Qué NO promete este contrato

- Garage: sin versionado ni Object Lock; los condicionales quedan
  `unknown` mientras no haya acreditación.
- SeaweedFS y Ceph: sin auditoría; todo `unknown`.
- La familia declarada es palabra de la configuración: declarar `aws`
  para un endpoint que no lo es queda fuera del contrato; el remedio es
  corregir el perfil o acreditar la familia con sondas propias (véase la
  sección anterior sobre sondas *opt-in*).

## Integración con la instalación: StorageBinding (HSP-404)

El chart de Helm de `hodei-artifacts` (`charts/hodei-artifacts`) declara
esta misma familia en su contrato de valores, sección `storageBinding`,
campo `contentFamily`, con **el mismo conjunto y la misma semántica**:
`aws`, `garage`, `rustfs`, `seaweedfs`, `ceph`, `localstack`, `unknown`.
El chart renderiza la familia como la variable `HODEI_CONTENT__S3__PROFILE`
que alimenta `[content.s3].profile`; sin declarar queda ausente, que es el
camino conservador de arriba.

Una sola fuente de verdad: la matriz vive en `hodei_hub_s3::capabilities`
(producto) y el chart solo la **cita** —no la duplica—: si este documento y
el código discrepan, manda el código. El chart, además, rechaza al
renderizar una familia fuera del conjunto y proyecta el contrato completo
(proveedor, capacidad, retención, redundancia y riesgo de doble
replicación) en el ConfigMap `<release>-storage-binding`, sin valores de
secretos.

## Referencias

- Escrituras condicionales de S3 (AWS):
  <https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html>
- API DeleteObject (AWS, `If-Match`):
  <https://docs.aws.amazon.com/AmazonS3/latest/API/API_DeleteObject.html>
- Compatibilidad S3 de Garage v2:
  <https://github.com/deuxfleurs-org/garage/blob/main-v2/doc/book/reference-manual/s3-compatibility.md>
- Baterías HSP-139/HSP-116: `crates/hodei-hub-s3/tests/`.
