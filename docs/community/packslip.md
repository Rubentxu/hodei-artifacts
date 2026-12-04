# Perfil Packslip: releases firmadas y listas de aprobación

Hodei publica y aprueba releases del perfil **Packslip**
(`release/v1` / `releases/v1`, <https://packslip.dev/release/v1/>). Un cliente
`mise` las lee con su backend `packslip:`.

Este documento describe qué hace el despliegue, qué identidades usa, cómo se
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

### `latest`: la versión activa más alta

Las dos listas nombran las versiones del proyecto y, de cada una, el puntero a
su bundle. Una versión retirada **no desaparece**: sigue en la lista, marcada
con `status: "yanked"` y con el motivo de la retirada, que es lo que el
cliente necesita para decir por qué la rechaza.

El campo `latest` de la lista es **la versión activa más alta**, no la versión
más alta de la lista: una versión retirada es una versión que el cliente
rechaza, y recomendarla apuntaría al cliente a una release que no puede
instalar. Si la lista **no tiene ninguna release activa**, `latest` no se
declara: el puntero es opcional en la especificación, y un puntero a una
versión que la lista no lleva la haría inválida.

### El orden de las versiones y lo que es una versión

Las listas nombran **versiones**, y el orden en que las nombran es un orden
**total**: cualquier par de versiones se compara, y la comparación de dos
versiones no depende de un tercero. Un orden que decidiese la categoría de
un nombre **por el par** comparado no sería transitivo, y el orden de la
lista dejaría de estar decidido.

El orden es el de la precedencia semver (`1.0.0` < `2.0.0` < `10.0.0`), y dos
versiones con la misma precedencia se ordenan por su nombre, de modo que el
orden de la lista es el mismo en cada respuesta.

Y este orden es una decisión de **Hodei**, no una exigencia del perfil: el
perfil dice que el orden de la lista de releases **no se consulta** y que el
cliente ordena por precedencia semver. El orden que Hodei sirve es, por tanto,
una decisión de presentación, y su único efecto es que la lista sea la misma
en cada respuesta.

Y una **versión** es un nombre que es semver estricto. El perfil de
`packslip.dev/release/v1` lo dice: *"`version` is a semver 2.0.0 version …
`packslip create` refuses anything else, and so does a consumer"*, y el
esquema de referencia exige que la versión de cada entrada de la lista sea un
semver estricto. Una release publicada bajo un nombre que no es semver
(`2.0`, `nightly`, `2024-01-01`) es un **identificador opaco**, no una
versión del perfil, y **no se nombra** en la lista.

No es una herejía del perfil de Hodei: una lista que lleva una entrada con un
nombre que no es semver **no la acepta el cliente**, ni siquiera cuando el
puntero `latest` es válido y la versión pedida está en la lista. Medido con
el cliente de referencia (`mise` 2026.12.1) sobre la lista que servía este
despliegue:

```
mise ERROR Failed to install packslip:mytool.example.com@1.0.0: verifying the release list of
packslip:mytool.example.com: statement is invalid: version must be semver 2.0.0
(MAJOR.MINOR.PATCH, with an optional prerelease part), got "2.0"
```

El mismo veredicto lo da la herramienta de referencia (`packslip verify` 1.11.6):
*verification failed: statement is invalid: version must be semver 2.0.0
(MAJOR.MINOR.PATCH, with an optional prerelease part), got "2.0"*. El
veredicto es el del **documento entero**, no el de una entrada: una lista que
el cliente rechaza no es una lista, es un documento que nadie puede usar.

`latest` es la **versión activa más alta** por ese mismo orden: la
recomendación es una **versión**, y nunca un identificador opaco. Si la
versión más alta está retirada, la recomendación cae a la siguiente versión
activa más alta. Un proyecto **sin ninguna versión activa** declara
**ninguna recomendación**: el puntero `latest` se omite de la lista, y el
puntero es opcional en el perfil.

Un proyecto cuyo release activo más alto es un **prerelease** (`2.0.0-rc.1`)
recomienda, sin embargo, la release estable más alta: un cliente salta los
prereleases salvo que los pida, y un puntero que nombra uno es un puntero
que el cliente no resuelve.

Los bytes **no** los sirve esta superficie. Los bundles y los artefactos son
assets de un repositorio raw y los sirve la superficie `raw`, con los mismos
bytes, el mismo digest y la misma puerta de confianza.

La lista de aprobación se sirve **para el proyecto que nombra la ruta**, y el
nombre del proyecto es **un segmento** del path (dos segmentos → `404`) y
**no** se valida como nombre de host: la ruta
`/.well-known/packslip/{proyecto}.json` se sirve tal cual, y lo que se nombra
en ella son las releases que ese repositorio publica bajo
`packslip/{proyecto}/`. En el despliegue de laboratorio el proyecto es el
mismo que Hodei publica (`mytool.example.com`), y la lista de aprobación
nombra la release del **fabricante** (2.0.0), no la que Hodei publica con su
propia clave (1.0.0).

### Las credenciales de las dos rutas

Las dos rutas del perfil son **rutas conocidas** (*well-known*), y eso no las
hace anónimas: una ruta conocida es una ruta que todo el mundo sabe, no una
ruta que todo el mundo lee.

- **Sin credencial: `401`.** Las dos rutas piden credencial, y una petición
  sin ella no llega al perfil.
- **Con credencial y sin permiso: `403`.** La decisión de Cedar se pide con
  la acción `DownloadAsset` sobre el **repositorio del despliegue**, que es el
  repositorio que la lista describe. Un `Deny` se responde con `403`, y nunca
  degrada a `404`.
- **Con credencial de otra cuenta: `403`.** El núcleo de la autorización no
  autoriza a un principal sobre el recurso de otra cuenta (§ 3).
- **Credenciales admitidas.** `Bearer <token>` en la cabecera `Authorization`,
  o la credencial `Basic` que trae un cliente que la lleva en su `.netrc` (el
  `mise` del laboratorio la lleva como la contraseña de la máquina). El token
  es el de un principal del catálogo, y el `DownloadAsset` se evalúa sobre el
  repositorio del despliegue, no sobre el del llamante.

La superficie `raw` de los bundles y los artefactos tiene su propia puerta, y
es la misma: sin credencial `401`, sin `DownloadAsset` `403`.

### La superficie y la puerta de la superficie `raw`

Las dos rutas del perfil **no dependen de la superficie `raw`**: se registran
cuando el perfil está activo (`packslip.enabled = true`), con independencia
de `security.raw_api_enabled`. Un despliegue que publica el perfil y tiene
cerrada la superficie `raw` sigue contestando en las dos rutas del perfil, y
contesta `404` en ellas cuando el perfil está desactivado, porque en ese caso
la ruta no existe. Los bundles y los artefactos que las listas señalan sí los
sirve la superficie `raw`, y con ella se abren y se cierran.

## 2. Las tres identidades

Son tres papeles, y el despliegue **comprueba que las claves configuradas
sean tres claves distintas** antes de arrancar:

- **Publisher**: firma las listas de releases del proyecto propio de Hodei.
- **Stamper**: firma las listas de aprobación de los proyectos de otros
  fabricantes.
- **Vendor**: la clave pública del fabricante. Hodei verifica el bundle del
  fabricante con ella **antes** de aprobarlo.

La comprobación no es una aspiración del documento: el arranque falla si la
clave del publisher y la del stamper son la misma, si alguna clave de
fabricante coincide con cualquiera de las dos, o si **dos claves de
fabricante son la misma** (dos fabricantes con la misma clave son un
fabricante declarado dos veces, y las identidades del perfil son distintas
también entre los fabricantes). La comparación es por **key id** y por
material de la clave, y **nunca** por la ruta: la misma clave escrita en
dos ficheros es la misma clave, y dos ficheros distintos no son dos claves
distintas. El error de arranque nombra los dos papeles que comparten la clave
(por ejemplo, `the packslip publisher and the packslip stamper are the same
key (...)`).

Lo que la comparación no dice es que las claves **deployed** sean tres: dice
que las claves que la configuración declara son tres. Si el despliegue
declara una sola clave de fabricante, esa es la que hay.

Una aprobación firmada con la clave de Hodei no suplanta al fabricante: la
firma del fabricante sigue siendo lo que acredita el bundle, y la firma de
Hodei dice que Hodei lo aprobó.

Las claves se nombran por **ruta** en la configuración y nunca se escriben en
ella: una clave en un fichero de configuración es una clave en cada copia de
ese fichero. Una clave configurada que no se puede leer impide el arranque.

## 3. Configuración

Las diez claves de la sección `[packslip]` y su tabla están en
[`configuration.md`](configuration.md) (§ 5.12). En resumen:

```toml
[packslip]
enabled = true
account = "hodei"                    # cuenta en la que publica el despliegue
project = "mytool.example.com"      # host del proyecto propio de Hodei
repository = "packslip"              # repositorio raw alojado
publisher_key_path = "/etc/hodei/packslip/publisher.key"
publisher_public_key_path = "/etc/hodei/packslip/publisher.pub"
stamper_key_path = "/etc/hodei/packslip/stamper.key"
stamper_public_key_path = "/etc/hodei/packslip/stamper.pub"
vendor_public_key_paths = ["/etc/hodei/packslip/vendor.pub"]
list_ttl_secs = 86400
```

`account` es **obligatoria** cuando el perfil está activo, y un despliegue que
no la declara no arranca. El perfil firma **siempre** sobre esa cuenta: el
repositorio que las listas describen se resuelve en la cuenta del despliegue,
y el del llamante no se mira. Sin esa cuenta, un principal autenticado que
tuviera un repositorio llamado como el del perfil recibiría una lista
**firmada con la clave del despliegue** que describiría sus propias releases,
indistinguible de una lista de las releases del despliegue.

### Quién puede leer las listas

**Solo un principal de la cuenta del despliegue.** La decisión de autorización
se pide sobre el repositorio del despliegue, y el núcleo de la autorización no
autoriza **nunca** a un principal sobre el recurso de otra cuenta: una
petición de otra cuenta se responde con `403`, y no con una lista. No es una
regla del perfil, es una regla del núcleo, y el perfil la hereda: la lista
firmada por el despliegue nunca sale de su cuenta.

Esto es más restrictivo que "basta con permiso de lectura", y es
deliberado: una lista firmada con la identidad del despliegue que describe
las releases de otra cuenta no se distinguiría de una lista de las releases
del propio despliegue.

`project` debe ser el **host** de `public_base_url`: una lista de un proyecto
de dominio se lee en el host del proyecto, y una lista publicada para otro host
se leería donde el despliegue no contesta. Un `project` que no sea un nombre
de host impide el arranque. La comparación es del **host**, no de la dirección
entera: un despliegue que sirve en un puerto (`https://mytool.example.com:8443`)
publica la lista del mismo host, y comparar la dirección entera dejaría sin
servir una lista que el cliente lee bien.

## 4. El estado mantenido del perfil

Dentro del repositorio raw **del despliegue**, bajo `packslip/{proyecto}/`:

| Ruta | Qué es |
| --- | --- |
| `{version}/packslip.sigstore.json` | El bundle firmado de la release |
| `{version}/{artefacto}` | Los artefactos de la release |
| `sequence/{n}` | La secuencia `n` de la lista |
| `withdrawn/{version}` | La retirada de `{version}`, con su motivo |

Las secuencias y las retiradas son **append-only**: cada valor es una
dirección propia. Lo garantiza el **perfil**, y no la política del
repositorio: un repositorio que permite el reemplazo de su contenido
(`raw.replace = "allow"`) reescribe lo que guarda en una dirección, y el
estado del perfil no se reescribe ni se borra. Con un fichero por valor,
publicar la siguiente secuencia o una nueva retirada es una dirección nueva
y nunca un reemplazo.

### El estado mantenido es un espacio de nombres reservado

`packslip/{proyecto}/withdrawn/**` y `packslip/{proyecto}/sequence/**` no son
contenido de una release, y **no son parte de lo que compra un permiso de
publicación de otra cuenta**:

- **El estado vive en el repositorio del despliegue, y en su cuenta.** El
  repositorio es el que declara `packslip.repository` y la cuenta es la que
  declara `packslip.account`; una cuenta que no es esa no llega al estado del
  despliegue, porque un repositorio se resuelve **en la cuenta de quien lo
  pide**. La reserva está **acotada a ese repositorio**: en el repositorio de
  otra cuenta, la forma `packslip/**/withdrawn/**` es contenido ordinario, y
  un despliegue sin perfil no reserva nada.
- **Una retirada no lleva firma propia**, y el despliegue la lee y la firma
  con su propia identidad: quien escribe el estado escribe lo que el
  despliegue firma después con su nombre. Un permiso de `UploadAsset` de
  otra cuenta no compra una retirada ni una secuencia, porque esa cuenta no
  llega al estado del despliegue; y quien puede publicar un bundle puede, en
  cambio, publicar un bundle que el cliente verifica contra la clave del
  fabricante, y una retirada no la verifica nadie.
- **Dentro de la cuenta del despliegue, el permiso de publicación sí escribe
  el estado**, y el que lo escribe no tiene que ser el publicador del
  perfil: el límite 12 lo dice con la consecuencia que tiene. Esa es la
  **única** respuesta del documento a quién escribe el estado, y esta
  sección la deja apuntando allí en vez de contestarla por su cuenta.
- **El estado es *append-only*, y lo es por el perfil y no por el
  repositorio.** Una retirada ya publicada **no se reescribe**: el `PUT` de
  otro contenido sobre la misma dirección se rechaza con `409` y un motivo
  explícito (`the maintained state of the packslip profile is append-only`),
  **aunque el repositorio permita el reemplazo** (`raw.replace = "allow"`).
  La política del repositorio decide qué pasa con el contenido que guarda;
  el estado del perfil no es contenido de una release, y el motivo de una
  retirada está **dentro de la lista firmada**: una retirada que se pudiera
  reescribir se podría también borrar.
- **Una retirada no se puede borrar.** El `DELETE` de una retirada o de una
  secuencia del repositorio del perfil se rechaza con `405` y un motivo
  explícito (`the maintained state of the packslip profile is append-only`), no
  con un `404` que se pudiera leer como una dirección que no está. Borrar una
  retirada volvería a poner su release en la lista firmada **como activa**, y
  una release activa es una release que cualquiera puede instalar.

Un despliegue **sin perfil** no reserva nada: no hay estado que mantener, y
la forma del estado es contenido ordinario en sus repositorios.

Consecuencias:

- **Una retirada no se puede reescribir** (el `PUT` de otro contenido sobre
  la misma dirección se rechaza con `409`) ni **borrar**, y el motivo de una
  retirada es inmutable. El rechazo lo dice el **perfil**, y no la política
  del repositorio: un repositorio con `raw.replace = "allow"` reescribe el
  contenido de una dirección, y no reescribe el estado del perfil.
- **La secuencia debe existir antes de la primera lista.** Si no hay ninguna
  secuencia publicada, la lista se responde con `503` en vez de firmarse con
  una secuencia inventada: la ausencia de una secuencia no prueba que nunca
  hubo una.
- **Una retirada se aplica a la versión que nombra, tal cual se escribe.** El
  nombre del fichero es la versión, y la retirada se lee bajo ese nombre.
  Una retirada que no es semver estricto **no se descarta en silencio**: se
  lee, y si no corresponde a ninguna release se avisa de ello, pero no se
  pierde. Y no puede corresponder a ninguna: una release cuyo nombre no es
  semver estricto **no se nombra** en la lista (§ 1), de modo que una
  retirada de `1.0` nombra una release que la lista no lleva. Una retirada
  perdida es una retirada que no ocurrió, y una release que sigue listada
  como activa es una release que cualquiera puede instalar.
- **El número de la secuencia es el del nombre del fichero**, no el de su
  contenido. El contenido se lee además, para saber que los bytes del
  fichero están: una secuencia cuyos bytes han desaparecido no es una
  secuencia publicada, y la lista se rechaza con `503`.

### Lo que el estado mantenido no pasa por la puerta de confianza

Los blobs de las retiradas y de las secuencias **no** se contrastan con la
puerta de confianza del repositorio: la puerta se aplica a los bundles y a
los artefactos de las releases, que son los que el cliente verifica. En
consecuencia, el **motivo** de una retirada se publica dentro de la lista
firmada aunque su blob no esté admitido por el canal. Es una consecuencia
del diseño, y conviene saberla: el motivo de una retirada es contenido del
despliegue, no contenido verificado por el fabricante.

### La asimetría de los códigos de error

Los dos fallos de contenido se cierran de dos maneras distintas, y las dos
cierran:

- Un **bundle** cuyo digest no cuadra con los bytes guardados se responde con
  `500` (es un fallo interno del almacén).
- Una **retirada** o una **secuencia** con los bytes ausentes o corruptos se
  responde con `503`, que dice que el estado del publicador no se puede leer
  ahora mismo.

Ninguno de los dos firma una lista: en los dos casos la lista se niega.

### La secuencia no es una marca de agua persistente

La secuencia que la lista declara **se recalcula a partir del catálogo
actual**: es el número más alto publicado bajo `sequence/`, y el lector no
exige que las secuencias publicadas formen una serie sin huecos. En
consecuencia:

- la secuencia **puede bajar** si el activo de la secuencia más alta deja de
  estar en el catálogo, porque lo que se lee es lo que hay. Lo que **no** puede
  hacer un cliente es producir ese borrado por la superficie `raw`: el
  `DELETE` del estado del perfil se rechaza con `405` y una secuencia
  publicada tampoco se reescribe, de modo que la secuencia sólo baja si el
  catálogo deja de tener el activo;
- la **continuidad la comprueba el cliente**, no el despliegue. Lo dice la
  especificación del perfil (`predicate.sequence`: *"A consumer refuses a list
  whose sequence is lower than one it has accepted"*), y el cliente la
  implementa guardando la secuencia más alta que aceptó para cada proyecto.
  El despliegue no guarda ninguna marca de agua: el estado que recuerda la
  secuencia es el del cliente. **Este incremento no mide ese comportamiento
  con el cliente**: lo declara como una regla de la especificación, y no como
  algo que la prueba haya comprobado.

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
| Instalación | La lista de dominio y la release firmada, con el cliente en el modo que **renuncia** a la comprobación del log de transparencia (`allow_unlogged = "true"` en su configuración) | Instala y registra como digest el de los bytes publicados |
| Pin equivocado | La lista no verifica bajo la clave fijada | `signature does not verify with the pinned key …` |
| Digest distinto | El digest del artefacto publicado y el que declara el documento firmado **difieren** | La release no se nombra en la lista; el cliente dice `the release list of packslip:<proyecto> has no version <versión>` |
| Release retirada | La versión está marcada como retirada en la lista | `packslip:<proyecto>@<versión> was withdrawn by the vendor: <motivo>` |
| Lista de releases sin log (modo estricto) | La lista de releases tampoco lleva entrada de log de transparencia | `verifying the release list of packslip:<proyecto>: bundle has no transparency log entry; pass --allow-unlogged to accept one` |
| Lista de aprobación sin log | La lista de aprobación no lleva entrada de log de transparencia | `verifying the stamp list from <host>: bundle has no transparency log entry; pass --allow-unlogged to accept one` |
| Release activo que es un prerelease | La release activa más alta es un prerelease (`2.0.0-rc.1`) y el cliente salta los prereleases salvo que los pida | `packslip:<proyecto>: skipping recommended 2.0.0-rc.1: absent, withdrawn, or excluded prerelease`: el cliente instala la release estable y la recomendación firmada no es la que resuelve |
| Release con un nombre que no es una versión | La versión de la release **no es semver estricto** | La release **no se nombra** en la lista. Antes de esa corrección, el cliente rechazaba la **lista entera**: `verifying the release list of packslip:<proyecto>: statement is invalid: version must be semver 2.0.0 (MAJOR.MINOR.PATCH, with an optional prerelease part), got "2.0"` |

La fila de la instalación lleva su condición porque **las dos** listas que el
despliegue firma van sin entrada de log de transparencia: la instalación
medida se hizo con el cliente en el modo que renuncia a esa comprobación
(§ 8, límite 2).

La fila del prerelease se midió con el cliente real: una lista que recomienda
un prerelease es **válida** —el perfil lo permite, y el veredicto es el del
documento, no el de la entrada—, pero el cliente **salta** la recomendación
(`skipping recommended 2.0.0-rc.1: absent, withdrawn, or excluded
prerelease`) e instala la release estable. La recomendación que el publicador
firmó no es la que el cliente resuelve, y por eso el despliegue no la firma:
recomienda la release estable más alta (§ 1).

La fila de la release con un nombre que no es una versión se midió **con el
cliente y con la herramienta de referencia**, sobre la lista que servía
este despliegue: el veredicto es el del **documento entero**, y no el de una
entrada. La lista llevaba un puntero `latest` válido y la versión pedida
estaba en la lista, y aun así el cliente la rechazó entera
(`statement is invalid: version must be semver 2.0.0 (MAJOR.MINOR.PATCH,
with an optional prerelease part), got "2.0"`), y `packslip verify` la
rechazó con el mismo motivo. Por eso el despliegue **no nombra** una
release cuyo nombre no es una versión (§ 1).

Tres precisiones que el perfil exige y que se miden, no se suponen:

- **El orden de las comprobaciones del cliente.** En la ruta del sello, el
  cliente pregunta primero por la **evidencia del log de transparencia** y
  solo después compara el pin. Una lista de aprobación sin esa evidencia se
  rechaza **igual con cualquier pin**: el pin no llega a compararse. Medido
  sobre el despliegue real: un pin de la clave que firmó la lista y un pin
  de otra clave producen el mismo error (`bundle has no transparency log
  entry; pass --allow-unlogged to accept one`). Por
  eso la comparación del pin **no se alcanza** en el camino servido con este
  cliente, y la separación de las identidades se certifica con la
  herramienta de referencia del perfil, como se dice más abajo.
- **El mismo orden, en la ruta de la lista de releases.** Medido también: en
  modo estricto, un pin de la clave que firmó la lista de releases y un pin
  de otra clave producen el **mismo** error (`verifying the release list of
  packslip:<proyecto>: bundle has no transparency log entry; pass
  --allow-unlogged to accept one`). La comparación del pin tampoco se
  alcanza en esta ruta.
- **La causa del digest la aplica el despliegue antes que el cliente.** El
  cliente nunca llega a comparar un digest propio en este caso: la release
  cuyo artefacto no es el que declara el documento firmado **no se nombra**
  en la lista. El cliente ve, y dice, que no hay esa versión.

### La separación de las identidades, medida con la herramienta de referencia

Con `packslip verify --pubkey … --allow-unlogged` sobre los bytes que el
despliegue sirve:

| Documento | Verifica **la firma** bajo | No verifica **la firma** bajo |
| --- | --- | --- |
| Lista de releases | La clave del **publisher** | La del stamper, la del fabricante |
| Lista de aprobación | La clave del **stamper** | La del publisher, la del fabricante |
| Bundle del fabricante | La clave del **fabricante** | La del publisher, la del stamper |

La tabla habla de **la firma**: `--allow-unlogged` **renuncia a la
comprobación del log de transparencia**, que es precisamente la comprobación
que el cliente `mise` **sí exige** en su modo estricto (el propio mensaje de
la herramienta lo dice: `pass --allow-unlogged to accept one`). Por eso la
herramienta de referencia verifica la firma donde el cliente rechaza, y las
dos cosas miden cosas distintas. La herramienta tampoco comprueba el
vencimiento de la lista ni compara su secuencia con la de una lista ya
aceptada: la especificación del perfil dice que eso es tarea del consumidor.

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

**El fixture usa una sola clave para las dos listas.** La lista de releases y
la lista de aprobación del fixture son el mismo fichero, con la misma firma, y
el pin del publisher y el del stamper son la misma clave. La topología real
(`publisher ≠ stamper`) **no se mide con el cliente** en este fixture: se
mide sobre el despliegue real, con la herramienta de referencia del perfil
(§ anterior). Lo que el fixture mide es el comportamiento del cliente ante el
pin, y no la separación de las identidades.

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

### La asimetría de la URL de los artefactos entre las dos listas

El control de la URL de los artefactos se aplica **solo en la lista de
releases**: el despliegue exige que el bundle que nombra un artefacto lo
apunte a su propia superficie `raw`, y una release que apunte a otro sitio no
se nombra. **En la lista de aprobación ese control no se aplica**: el bundle
del fabricante puede declarar cualquier URL de artefacto, y el cliente
descargaría de ahí.

La asimetría **no rompe la integridad**, porque lo que la salvaguarda es el
digest: el despliegue verifica que su copia local del artefacto cuadra con el
digest que declara el documento firmado, y el cliente verifica el digest de lo
que descarga contra ese mismo documento firmado. Un artefacto que no cuadre se
rechaza. Lo que la asimetría cambia es **dónde** se descarga, y por eso la
afirmación de la lista de releases —que los artefactos se sirven por la
superficie `raw` del despliegue— es una propiedad de **esa** lista, y no de
las dos.

Lo que la ejecución medida dice es más estrecho: en ella, el contenido que
las listas señalan **sí** vino de la superficie `raw` del despliegue. Eso es
una medición de la ejecución, no una garantía de la lista de aprobación.

## 8. Límites conocidos

Estos límites son reales y no están resueltos en este incremento:

1. **La instalación necesita red.** El cliente descarga la lista, el bundle y
   los artefactos por HTTPS desde el host del despliegue. **No hay instalación
   air-gap probada**: sin red, el cliente no resuelve la lista. No se promete
   lo que no se ha medido.
2. **Ninguna de las dos listas que firma el despliegue la consume hoy el
   cliente `mise` en su modo estricto.** El cliente exige evidencia de log de
   transparencia en el documento que verifica y la exige **antes** de
   comparar el pin; el despliegue firma con clave propia y no opera un log.
   **Las dos listas** —la de releases y la de aprobación— van sin entrada de
   log de transparencia, y en modo estricto el cliente rechaza **las dos**,
   con el mismo motivo:
   - lista de releases: `verifying the release list of packslip:<proyecto>:
     bundle has no transparency log entry; pass --allow-unlogged to accept
     one`;
   - lista de aprobación: `verifying the stamp list from <host>: bundle has
     no transparency log entry; pass --allow-unlogged to accept one`.

   En ambos casos **la comparación del pin no se alcanza**: un pin de la clave
   que firmó la lista y un pin de otra clave producen el mismo error (§ 6).
   Es un límite conocido y declarado, no un comportamiento verificado como
   correcto. La política del stamper está medida con el cliente sobre el
   fixture del laboratorio (§ 6), que sí lleva esa evidencia.
   **`--allow-unlogged` no arregla el camino servido**: es una opción del
   *consumidor*, y lo que falta en el camino servido es del *despliegue* (la
   entrada del log de transparencia de la lista que el despliegue firma). Con
   esa opción el cliente aceptaría la lista que el despliegue sirve; lo que
   el despliegue no publica es un log de transparencia, y esa es la parte que
   este incremento no resuelve.
   **La instalación que la prueba de integración midió se hizo con esa
   renuncia**: el cliente del laboratorio se configura con
   `allow_unlogged = "true"` en su `mise.toml`, que es lo que le permite
   instalar la release que el despliegue sirve. La instalación medida es, por
   tanto, una instalación **con la comprobación del log de transparencia
   renunciada**, y no una instalación en modo estricto.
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
   ya publicada se rechaza con `409` (`the maintained state of the packslip
   profile is append-only`) y no se puede corregir su motivo; por eso el
   diseño es *append-only* y por eso una nueva retirada es una dirección
   nueva. El rechazo lo dice el **perfil** y no la política del repositorio:
   un repositorio con `raw.replace = "allow"` reescribe el contenido de una
   dirección, y el estado del perfil no.
8. **La puerta de confianza se ejercita en el canal `Open`.** El E2E corre
   con el canal por defecto, `Open`, y en ese canal la admisión no retira
   ningún activo: el comportamiento fail-closed del canal `Trusted` (donde un
   digest no admitido deja de servirse) **no** queda cubierto por esta
   prueba. Es un límite declarado del alcance de la prueba, no un
   comportamiento verificado aquí.
9. **`list_ttl_secs = 0` publica una lista ya expirada.** El despliegue la
   firma y la sirve sin error, y el consumidor la rechaza por `expires_at`
   (así lo dice la especificación: *"A consumer refuses an expired list"*).
   El valor por defecto es de 24 horas; un `0` es una configuración que
   publica listas que nadie puede usar.
10. **La continuidad de la secuencia no se ha medido con el cliente.** La regla
    (el consumidor rechaza una lista cuya secuencia sea menor que la que ya
    aceptó) es de la especificación del perfil (§ 4), y este incremento la
    declara, pero no la ha comprobado contra el cliente real.
11. **Las listas no salen de la cuenta del despliegue.** Un principal de otra
    cuenta recibe `403` al pedirlas, porque el núcleo de la autorización no
    autoriza a un principal sobre el recurso de otra cuenta. La consecuencia
    es que un cliente `mise` de otro registro (o de otra cuenta del mismo
    registro) no puede leer las listas de este despliegue: el perfil no es un
    servicio público de listas, y por eso no se ha medido con un cliente de
    otra cuenta.
12. **Dentro de la cuenta del despliegue, el permiso de publicación escribe el
    estado.** La reserva del estado mantenido está acotada al repositorio del
    perfil y a la cuenta del despliegue (§ 4), y dentro de esa cuenta el
    estado lo escribe quien tenga `UploadAsset` en ese repositorio: una
    retirada **nueva** (no la reescritura de una ya publicada, que se rechaza
    con `409`, ni el borrado, que se rechaza con `405`) **y una secuencia
    nueva** las puede publicar un principal con ese permiso, sin que ese
    principal sea el publicador del perfil. La consecuencia de las
    secuencias es **más dura** que la de las retiradas: el lector toma la
    **secuencia mayor** publicada, de modo que una secuencia publicada por un
    principal que no es el publicador **fija el número de la lista** de forma
    permanente —el publicador no puede bajarlo, porque bajarlo sería
    publicar una secuencia nueva que el lector no elige— y el despliegue la
    firma después con su propia identidad, aunque nadie autorizado la
    publicara. El efecto está medido en la prueba de integración del perfil
    (`the_state_of_the_profile_is_written_by_any_principal_with_the_permission`).
    Distinguir al publicador del perfil de otro principal de la misma cuenta
    pide una acción de autorización propia del perfil, y este incremento no la
    introduce.
13. **Una entrada ilegible del estado tumba las dos listas del proyecto, y no
    hay vía de reparación por la superficie del perfil.** El estado mantenido
    se lee entero antes de firmar: una retirada o una secuencia cuyos bytes no
    se pueden leer, o cuyo texto no es UTF-8 válido, hacen que **las dos**
    listas del proyecto se respondan con `503`. No es una retirada antigua la
    que lo provoca: cualquier entrada bajo
    `packslip/{proyecto}/withdrawn/**` o `packslip/{proyecto}/sequence/**`
    que no se puede leer basta para tumbarlas, incluso una entrada que no
    nombra ninguna release. Y como el estado es *append-only* por diseño (la
    reescritura se rechaza con `409` y el borrado con `405`, § 4), **no se
    puede reparar por la superficie del perfil**: hay que reparar el almacén,
    fuera de esta superficie. El despliegue registra el `asset_path`
    y el digest de la entrada que no pudo leer, para que el operador sepa
    cuál es, pero el acantilado de disponibilidad es real: un solo byte
    ilegible deja al proyecto sin listas hasta que se repare el contenido.
14. **La URL de los artefactos solo está controlada en la lista de releases.**
    En la lista de aprobación el bundle del fabricante puede declarar
    cualquier URL de artefacto, y el cliente descargaría de ahí (§ 7). La
    integridad la salva el digest firmado, y no la URL.
15. **Una release cuyo nombre no es una versión no se nombra, y una lista sin
    versiones activas no declara recomendación.** El perfil del documento
    (`packslip.dev/release/v1`) exige que la versión de cada entrada de la
    lista sea un semver estricto, y un cliente conforme **rechaza la lista
    entera** cuando una entrada lleva otro nombre: el veredicto es el del
    documento, no el de la entrada, y un puntero `latest` válido no lo
    salva (§ 1). Por eso una release publicada bajo un nombre que no es
    semver (`2.0`, `nightly`, `2024-01-01`) **no se nombra**: se registra con
    un aviso y la lista sigue siendo una lista que el cliente acepta. Y una
    lista cuyas versiones están **todas retiradas** se sirve **sin puntero
    `latest`**: el puntero es opcional en el perfil, y un puntero a una
    versión que el cliente rechaza es peor que no tener puntero.
    Y una release con un nombre que no es una versión **queda publicada**:
    el despliegue la acepta, sus bytes los sirve la superficie `raw` con el
    mismo digest, y el catálogo la registra, pero **no aparece en ninguna
    lista** —ni en la de releases ni en la de aprobación—, porque ninguna
    lista nombra un nombre que no es una versión. La única señal es el aviso
    del despliegue (`hodei_artifacts::packslip`), que nombra el repositorio,
    el proyecto y la versión; el operador que la publicó la ve **solo en el
    log**, y no hay ninguna superficie del perfil que liste lo publicado y no
    nombrado. Silenciar en la lectura es lo que salvaguarda al cliente; el
    hueco que deja es de visibilidad del operador, y cerrarlo rechazando en
    la publicación —no aceptando una release que el perfil no admite— es una
    decisión de producto aparte.
