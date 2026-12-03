# Perfil Packslip: releases firmadas y listas de aprobación

Hodei publica y aprueba releases del perfil **Packslip**
(`release/v1` / `releases/v1`, <https://packslip.dev/release/v1/>). Un cliente
`mise` las lee con su backend `packslip:`.

Este documento describe qué hace el despliegue, qué identities usa, cómo se
mantiene el estado del perfil y qué límites tiene. No sustituye al contrato de
la tarea HSP-378 ni al perfil publicado por el proyecto de referencia.

---

## 1. Las dos superficies

| Superficie | Ruta | Qué es | Quién la firma |
| --- | --- | --- | --- |
| Lista de releases | `GET /.well-known/packslip.json` | Las versiones que publica el despliegue, con el puntero al bundle de cada una | La clave **publisher** |
| Lista de aprobación | `GET /.well-known/packslip/{proyecto}.json` | Las versiones del proyecto que nombra la ruta que este registro aprueba | La clave **stamper** |

Las dos son **proyecciones**: se derivan de lo que está publicado en el
repositorio raw, y se firman en el momento de servirlas. Una versión cuyo
bundle o cuyo artefacto no está publicado, o cuya firma no verifica bajo una
clave de confianza, no se nombra.

Los bytes **no** los sirve esta superficie. Los bundles y los artefactos son
assets de un repositorio raw y los sirve la superficie `raw`, con los mismos
bytes, el mismo digest y la misma puerta de confianza.

La lista de aprobación se sirve **para el proyecto que nombra la ruta**, y el
nombre no se valida: la ruta `/.well-known/packslip/{proyecto}.json` se sirve
tal cual, y lo que se nombra en ella son las releases que ese repositorio
publica bajo `packslip/{proyecto}/`. En el despliegue de laboratorio el
proyecto es el mismo que Hodei publica (`mytool.example.com`), y la lista de
aprobación nombra la release del **fabricante** (2.0.0), no la que Hodei
publica con su propia clave (1.0.0).

### La superficie y la puerta de la superficie `raw`

Las dos rutas del perfil **no dependen de la superficie `raw`**: se registran
cuando el perfil está activo (`packslip.enabled = true`), con independencia
de `security.raw_api_enabled`. Un despliegue que publica el perfil y tiene
cerrada la superficie `raw` sigue contestando en las dos rutas del perfil, y
contesta `404` en ellas cuando el perfil está desactivado, porque en ese caso
la ruta no existe. Los bundles y los artefactos que las listas señalan sí los
sirve la superficie `raw`, y con ella se abren y se cierran.

## 2. Las tres identities

Son tres claves, y el despliegue **comprueba que sean tres claves
distintas** antes de arrancar:

- **Publisher**: firma las listas de releases del proyecto propio de Hodei.
- **Stamper**: firma las listas de aprobación de los proyectos de otros
  fabricantes.
- **Vendor**: la clave pública del fabricante. Hodei verifica el bundle del
  fabricante con ella **antes** de aprobarlo.

La comprobación no es una aspiración del documento: el arranque falla si la
clave del publisher y la del stamper son la misma, o si alguna clave de
fabricante coincide con cualquiera de las dos. La comparación es por **key id**
y por material de la clave, y **nunca** por la ruta: la misma clave escrita en
dos ficheros es la misma clave, y dos ficheros distintos no son dos claves
distintas. El error de arranque nombra los dos papeles que comparten la clave
(por ejemplo, `the packslip publisher and the packslip stamper are the same
key (...)`).

Una aprobación firmada con la clave de Hodei no suplanta al fabricante: la
firma del fabricante sigue siendo lo que acredita el bundle, y la firma de
Hodei dice que Hodei lo aprobó.

Las claves se nombran por **ruta** en la configuración y nunca se escriben en
ella: una clave en un fichero de configuración es una clave en cada copia de
ese fichero. Una clave configurada que no se puede leer impide el arranque.

## 3. Configuración

Las nueve claves de la sección `[packslip]` y su tabla están en
[`configuration.md`](configuration.md) (§ 5.12). En resumen:

```toml
[packslip]
enabled = true
project = "mytool.example.com"      # host del proyecto propio de Hodei
repository = "packslip"              # repositorio raw alojado
publisher_key_path = "/etc/hodei/packslip/publisher.key"
publisher_public_key_path = "/etc/hodei/packslip/publisher.pub"
stamper_key_path = "/etc/hodei/packslip/stamper.key"
stamper_public_key_path = "/etc/hodei/packslip/stamper.pub"
vendor_public_key_paths = ["/etc/hodei/packslip/vendor.pub"]
list_ttl_secs = 86400
```

`project` debe ser el **host** de `public_base_url`: una lista de un proyecto
de dominio se lee en el host del proyecto, y una lista publicada para otro host
se leería donde el despliegue no contesta. Un `project` que no sea un nombre
de host impide el arranque.

## 4. El estado mantenido del perfil

Dentro del repositorio raw, bajo `packslip/{proyecto}/`:

| Ruta | Qué es |
| --- | --- |
| `{version}/packslip.sigstore.json` | El bundle firmado de la release |
| `{version}/{artefacto}` | Los artefactos de la release |
| `sequence/{n}` | La secuencia `n` de la lista |
| `withdrawn/{version}` | La retirada de `{version}`, con su motivo |

Las secuencias y las retiradas son **append-only**: cada valor es una
dirección propia. Un repositorio raw publica una dirección una vez, así que un
publicador que solo pudiera reescribir un fichero recibiría un conflicto
(`409`) la segunda vez; con un fichero por valor, publicar la siguiente
secuencia o una nueva retirada es una dirección nueva y nunca un reemplazo.

Consecuencias:

- **Una retirada no se puede reescribir ni borrar sin borrar el asset**, y el
  motivo de una retirada es inmutable.
- **La secuencia debe existir antes de la primera lista.** Si no hay ninguna
  secuencia publicada, la lista se responde con `503` en vez de firmarse con
  una secuencia inventada: la ausencia de una secuencia no prueba que nunca
  hubo una.
- **Una retirada se aplica a la versión que nombra, tal cual se escribe.** El
  nombre del fichero es la versión: una retirada de `1.0` retira la release
  cuya versión es `1.0`, aunque `1.0` no sea semver estricto. Una retirada
  que no es semver **no se descarta en silencio**: se lee, y si no
  corresponde a ninguna release se avisa de ello, pero no se pierde. Una
  retirada perdida es una retirada que no ocurrió, y una release que sigue
  listada como activa es una release que cualquiera puede instalar.

### La secuencia no es una marca de agua persistente

La secuencia que la lista declara **se recalcula a partir del catálogo
actual**: es el número más alto publicado bajo `sequence/`, y el lector no
exige que las secuencias publicadas formen una serie sin huecos. En
consecuencia:

- la secuencia **puede bajar** si el activo de la secuencia más alta se borra
  del catálogo, porque lo que se lee es lo que hay;
- la **continuidad la comprueba el cliente**, no el despliegue: `mise`
  recuerda la secuencia más alta que aceptó para cada proyecto y rechaza una
  lista cuya secuencia sea menor que la ya aceptada. El despliegue no guarda
  ninguna marca de agua: el estado que recuerda la secuencia es el del
  cliente.

### Por qué no es un formato nuevo

El bundle y los artefactos se publican en un repositorio raw, con el mismo
formato de cualquier otro asset raw. No hay un formato Packslip propio: lo que
se sirve por `raw` es lo que el fabricante entregó, byte a byte.

## 5. Rotación de claves

- **Publisher y stamper.** La rotación se hace publicando la nueva clave
  pública en la configuración y reiniciando. La clave antigua sigue siendo
  válida para las listas ya servidas, y los clientes que fijan la clave
  vieja siguen aceptando firmas viejas: por eso la rotación necesita que los
  clientes fijen la nueva clave **antes** de que el despliegue deje de usar
  la vieja. La ventana segura es solapada: primero la clave nueva en la
  configuración del cliente, después en la del servidor.
- **Vendor.** La clave pública del fabricante se añade a
  `vendor_public_key_paths` antes de que Hodei apruebe sus releases. Sin esa
  clave, la lista de aprobación no nombra ninguna release de ese fabricante:
  una aprobación de una release que nadie verificó no es una aprobación.
- **Consecuencia de una rotación incompleta.** Si el servidor rota sin que los
  clientes fijen la clave nueva, las listas se firman con una clave que los
  clientes no aceptan y se rechazan. Es el fallo ruidoso, que es el
  preferible.

## 6. Lo que el cliente real hace

Verificado con `mise` 2026.12.1 y `packslip` 1.11.6 del toolchain de
laboratorio, sobre el despliegue real (no sobre un simulacro). Cada causa de
rechazo tiene su motivo nombrado, y cada motivo se distingue de los demás:

| Caso | Qué lo provoca | Qué dice el cliente |
| --- | --- | --- |
| Instalación | La lista de dominio y la release firmada | Instala y registra como digest el de los bytes publicados |
| Pin equivocado | La lista no verifica bajo la clave fijada | `signature does not verify with the pinned key …` |
| Digest distinto | El digest del artefacto publicado y el que declara el documento firmado **difieren** | La release no se nombra en la lista; el cliente dice `the release list of packslip:<proyecto> has no version <versión>` |
| Release retirada | La versión está marcada como retirada en la lista | `packslip:<proyecto>@<versión> was withdrawn by the vendor: <motivo>` |
| Lista de aprobación sin log | La lista de aprobación no lleva entrada de log de transparencia | `verifying the stamp list from <host>: bundle has no transparency log entry; pass --allow-unlogged to accept one` |

Dos precisiones que el perfil exige y que se miden, no se suponen:

- **El orden de las comprobaciones del cliente.** En la ruta del sello, el
  cliente pregunta primero por la **evidencia del log de transparencia** y
  solo después compara el pin. Una lista de aprobación sin esa evidencia se
  rechaza **igual con cualquier pin**: el pin no llega a compararse. Medido
  sobre el despliegue real: un pin de la clave que firmó la lista y un pin
  de otra clave producen el mismo error (`bundle has no transparency log
  entry; pass --allow-unlogged to accept one`) y las mismas peticiones. Por
  eso la comparación del pin **no se alcanza** en el camino servido con este
  cliente, y la separación de las identidades se certifica con la
  herramienta de referencia del perfil, como se dice más abajo.
- **La causa del digest la aplica el despliegue antes que el cliente.** El
  cliente nunca llega a comparar un digest propio en este caso: la release
  cuyo artefacto no es el que declara el documento firmado **no se nombra**
  en la lista. El cliente ve, y dice, que no hay esa versión.

### La separación de las identidades, medida con la herramienta de referencia

Con `packslip verify --pubkey … --allow-unlogged` sobre los bytes que el
despliegue sirve:

| Documento | Verifica bajo | No verifica bajo |
| --- | --- | --- |
| Lista de releases | La clave del **publisher** | La del stamper, la del fabricante |
| Lista de aprobación | La clave del **stamper** | La del publisher, la del fabricante |
| Bundle del fabricante | La clave del **fabricante** | La del publisher, la del stamper |

La negativa nombra la firma: `verification failed: signature does not verify
with the pinned key <id>`. Las tres claves son reales y distintas: las dos del
laboratorio (`keys/release.*` y `keys/other.*`) y una tercera generada por el
propio `packslip keygen` en el directorio temporal de la prueba, que nunca
entra en el repositorio.

### La política del stamper, medida con el cliente

La semántica del perfil, medida sobre el fixture del laboratorio (una lista
que **sí** lleva entrada de log de transparencia):

- Con el pin en la clave que firmó la lista de aprobación, el cliente
  instala la release que esa lista aprueba.
- Con el pin en otra clave, el cliente rechaza y nombra la firma de la lista
  de aprobación.

Lo que el despliegue firma hoy (la lista de aprobación de Hodei) no lleva
entrada de log, y por eso el cliente lo rechaza antes de comparar el pin
(§ 8.2).

## 7. El alcance real de las consultas

Medido sobre el cliente real, en la ejecución completa, y con un instrumento
que registra **todas** las aperturas de túnel, no solo las del host del
despliegue:

- El perfil se lee en **exactamente dos documentos**: `GET
  /.well-known/packslip.json` (la lista de releases) y `GET
  /.well-known/packslip/{proyecto}.json` (la lista de aprobación). No hay
  ningún otro documento del perfil en el registro.
- **No se contactó ningún host distinto del del despliegue.** El proxy de
  laboratorio registra cada `CONNECT` con su host, y en la ejecución completa
  todos los túneles son del host del despliegue: la afirmación es una
  medición del instrumento y no una ausencia de evidencia en él. Por eso
  **no hay mirror** en la configuración del cliente ni consulta alguna a un
  mirror.
- **No hay endpoint propio de retiradas.** Una retirada viaja **dentro** de la
  lista de releases, con `status: "yanked"` y su motivo; el cliente no pide
  ninguna ruta de retirada.
- El resto de lo que se pide es el contenido que las listas señalan, servido
  por la superficie `raw` (`/repository/…`).

Todo esto se pide por **HTTPS** al host del despliegue.

## 8. Límites conocidos

Estos límites son reales y no están resueltos en este incremento:

1. **La instalación necesita red.** El cliente descarga la lista, el bundle y
   los artefactos por HTTPS desde el host del despliegue. **No hay instalación
   air-gap probada**: sin red, el cliente no resuelve la lista. No se promete
   lo que no se ha medido.
2. **La lista de aprobación de Hodei no la consume hoy el cliente `mise` en
   su modo estricto.** El cliente exige evidencia de log de transparencia en
   la lista de aprobación y la exige **antes** de comparar el pin; el
   despliegue firma con clave propia y no opera un log. En el camino servido,
   el cliente rechaza la lista con `bundle has no transparency log entry; pass
   --allow-unlogged to accept one` y **la comparación del pin no se
   alcanza**. Es un límite conocido y declarado, no un comportamiento
   verificado como correcto. La política del stamper está medida con el
   cliente sobre el fixture del laboratorio (§ 6), que sí lleva esa evidencia.
3. **Sin atomicidad entre catálogo y contenido.** El escaneo de assets y las
   lecturas posteriores de contenido no son una instantánea única. Una
   publicación o una retirada concurrente puede dejar la lista a medio
   camino.
4. **La ausencia y la eliminación no se distinguen.** Si el asset de una
   retirada o de una secuencia desaparece del catálogo, el perfil no puede
   distinguirlo de "nunca existió"; la retirada en concreto se trata como
   ausente. Esto es lo que obliga a la secuencia a existir desde el principio.
5. **La validez semántica es parcial.** Se rechazan los errores de integridad,
   el UTF-8 inválido y los caracteres de control no permitidos, pero no toda
   alteración semántica que siga siendo texto válido.
6. **El mirror no está probado del lado del servidor.** El alcance real del
   proxy en este perfil (repositorio `proxy` o `group` en lugar de `hosted`)
   no está verificado; la superficie de listas solo sirve repositorios
   alojados y responde `404` en los demás. Del lado del cliente, lo que sí
   está medido es que **no se contacta ningún host distinto del despliegue**
   (§ 7).
7. **La dirección de una retirada es inmutable.** Sobrescribir una retirada
   ya publicada se rechaza con `409` (`the path already holds another
   content`) y no se puede corregir su motivo; por eso el diseño es
   *append-only* y por eso una nueva retirada es una dirección nueva.
8. **La puerta de confianza se ejercita en el canal `Open`.** El E2E corre
   con el canal por defecto, `Open`, y en ese canal la admisión no retira
   ningún activo: el comportamiento fail-closed del canal `Trusted` (donde un
   digest no admitido deja de servirse) **no** queda cubierto por esta
   prueba. Es un límite declarado del alcance de la prueba, no un
   comportamiento verificado aquí.
