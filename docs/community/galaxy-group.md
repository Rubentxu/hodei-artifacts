# Group de Ansible Galaxy (collections)

Un repositorio de formato `galaxy` en modo **group** es una lista ordenada de
miembros (hosted y proxy) detrás de un solo servidor de collections. El
cliente (`ansible-galaxy` 2.19.x) pregunta a Hodei por una colección, por
sus versiones y por sus bytes, y el servicio decide qué miembro responde de
cada pregunta.

Esta página es la referencia de uso de ese modo. La gramática del dialecto
vive en [`crates/hodei-catalog/src/galaxy.rs`](../../crates/hodei-catalog/src/galaxy.rs)
y sus efectos en [`src/handlers/galaxy.rs`](../../src/handlers/galaxy.rs).

## 1. Qué resuelve el group

La regla de lectura del group es la **identidad de la versión**:

> Una **versión de collection** (`namespace.name@version`) pertenece al
> **primer miembro que la declara**. Su artefacto, su digest, sus
> dependencias y sus firmas los sirve ese miembro y solo ese miembro.

Consecuencias, que son el contrato entero:

- Una versión **nunca** se compone con partes de otro miembro: los bytes que
  el cliente descarga son los del miembro dueño, y el `sha256` que declara el
  documento de versión es el de esos mismos bytes.
- El listado de las versiones de **una** colección
  (`/api/v3/collections/{ns}/{name}/versions/`) es la **unión** de lo que
  declaran los miembros *de esa colección*: cada versión aparece **una
  sola vez**, la del primer miembro que la declara, y la sirve ese
  miembro. Las colecciones distintas tienen listados distintos: la de la
  cuenta y la de un upstream no se mezclan en un mismo listado, y el
  cliente las pide una por una.
- El listado **no** es donde se niegan las colisiones: sus entradas solo
  llevan la versión y su fecha, y no hay ninguna identidad que contrastar.
  La colisión se niega donde la identidad importa: en el **documento de
  versión** y en el **artefacto**.
- El cliente resuelve **las dependencias** de la colección instalada contra el
  **mismo** servidor: el group. Una dependencia que solo tiene un upstream
  la resuelve el miembro *proxy* del group, y sus bytes los baja el cliente
  de la ruta del group.
- El documento de versión que sirve el group lleva **la base del group**:
  el `href`, el `download_url` y el `links.next` son rutas de Hodei, así que
  el cliente nunca se sale del group hacia el upstream.

El grupo **no guarda nada**: no hay documento ni artefacto propios, y todo lo
que sirve viene de un miembro.

## 2. Cómo se declara el repositorio

El repositorio se declara con `POST /api/v1/catalog/repositories`, con el
formato `galaxy`, el modo `group` y la lista ordenada de sus miembros en
`settings.group`:

```json
{
  "name": "galaxy-all",
  "format": "galaxy",
  "mode": "group",
  "settings": {
    "group": {
      "members": ["galaxy-owned", "galaxy-upstream"]
    }
  }
}
```

- `name` es la clave del repositorio dentro de la cuenta, y es la que va
  después de `/galaxy/` en la ruta del cliente.
- `settings.group.members` es la lista de las **claves** de los repositorios
  miembro, en el orden de la precedencia.
- Los miembros tienen que ser **del mismo formato** que el group: un
  miembro de otro formato hace que el group no se resuelva, y se contesta
  con un error de disponibilidad en vez de con una respuesta a medias.

El **orden es la precedencia**: se consulta a los miembros en ese orden. Los
miembros pueden ser repositorios *hosted* y *proxy* de la misma cuenta, y
también otros **groups** (hasta `MAX_DEPTH` niveles). Un group anidado **no
cambia nada de lo que se sirve**: se **aplana en sus hojas** —los repositorios
*hosted* y *proxy* que declara, en su orden— y esas hojas ocupan el lugar
del group anidado en la precedencia.

El servidor del cliente es el del group:

```bash
# La credencial del hub, que el cliente manda como `Authorization: Token`.
ansible-galaxy collection install hodei.own:1.0.0 \
  --server https://hodei.example/galaxy/galaxy-all \
  --api-key "$HODEI_TOKEN"
```

La colección propia se publica contra el miembro *hosted*, nunca contra el
group:

```bash
ansible-galaxy collection publish hodei-own-1.0.0.tar.gz \
  --server https://hodei.example/galaxy/galaxy-owned \
  --api-key "$HODEI_TOKEN"
```

## 3. Lo que el group **no** hace

- **No publica.** Un `ansible-galaxy collection publish` contra el group es
  un `405`: se publica contra el miembro *hosted*, nunca contra el group.
  El `405` es lo que contesta la superficie cuando el principal **puede**
  escribir; sin permiso de escritura, Cedar deniega antes y lo que se
  contesta es un `403`.
- **No deja que un upstream impersone a la cuenta.** Una colección que un
  repositorio *hosted* de la cuenta ya tiene es **reservada**: los miembros
  *proxy* del group no aportan nada para ella, ni en vivo ni desde la caché,
  y el upstream ni siquiera se consulta. La reserva manda sobre la
  precedencia de todos los miembros *proxy*. La reserva **no depende de que
  el principal pueda leer** el repositorio *hosted* que la tiene: el
  recorrido descubre todos los repositorios de la cuenta, y uno que el
  principal no puede leer también reserva. El coste de esa regla, dicho
  sin rodeos, es un **oráculo sobre el contenido de la propia cuenta** del
  principal —y solo de la propia—: quien puede leer el *hosted* ve la
  versión de la cuenta, y quien no puede leerlo obtiene un `404` donde un
  grupo sin la reserva devolvería la versión del upstream. No dice nada de
  la cuenta de nadie más, y es la misma regla que aplican los grupos de
  Conan y de Helm. La regla está **decidida**: la alternativa que se
  consideró —que un miembro *proxy* aportara la colección cuando la cuenta
  la tiene pero el principal no puede leer el *hosted*— se rechazó porque
  dejaría que un upstream sirviera una colección que la cuenta ya tiene,
  que es justo la impersonación que este apartado prohíbe; y porque
  rompería la coherencia con los grupos de Conan y de Helm.
- **No falla abierto.** Un miembro *proxy* cuyo upstream **falla** (no
  responde, la red no está) o **rechaza** la petición (un `403`) **detiene**
  la resolución: la respuesta dependería del estado de salud de los miembros,
  y una resolución que cambia con la salud de un miembro es una resolución
  que mezcla. El cliente recibe un **`502`**: el error del miembro se
  **traduce** a ese estado (una negativa del upstream se traduce a
  `Untrustworthy`, que también es un `502`), y **no** se sustituye por la
  versión de otro miembro; el trail de la resolución nombra al miembro que
  falló. La excepción es la **copia verificada** del propio miembro: si su
  política declara `stale_if_error_secs` (0 por defecto), el miembro contesta
  desde su caché lo que ya verificó, y lo que contesta sigue siendo suyo.
- **Un `404` del upstream no es un fallo: es una ausencia.** Cuando el
  upstream de un miembro *proxy* responde `404` a la colección, el group lo
  lee como lo que es —ese miembro **no tiene** esa colección— y **continúa
  con el siguiente miembro**: lo que se sirve es lo del miembro que sí la
  declara. Es la convención de los grupos del release (Conan y Cargo la
  tienen también), y por eso aquí **no** se promete un `502` siempre. **Con
  su coste**: un `404` del upstream puede ser también un destino que la
  **política de salida** del servicio no permite (una salida fuera de alcance
  se traduce a `NotFound`), y en ese caso no es una ausencia sino un **fallo
  de configuración** del miembro: el group lo trata como una ausencia y
  continúa con el siguiente miembro. Quien opera el servicio tiene que
  permitir ese destino en la política de salida del miembro; el group no
  distingue los dos `404`.
- **No compone identidades que se contradicen.** Si dos miembros declaran la
  misma versión con **distinto digest** o con **distintas firmas**, el group
  contesta **409** en lugar de elegir uno: los bytes de una versión no
  pueden depender de qué miembro respondió. La negativa es del **documento
  de versión** y del **artefacto**, que son donde la identidad importa; el
  listado de las versiones se sirve, y sus entradas solo llevan la versión
  y su fecha.
- **No sirve la API de roles.** La superficie es de collections v3; la API
  legacy de roles no se anuncia ni se responde.
- **No entrega la URL del upstream.** El `download_url` que el group
  declara es una ruta del group, y la redirección firmada que el upstream
  declare la sigue el miembro *proxy*, dentro de su propia política de
  salida (ver [`galaxy-proxy.md`](galaxy-proxy.md)).

## 4. Permisos y aislamiento

- La decisión de Cedar se toma sobre el **group** (`DownloadAsset` sobre su
  HRN) y **sobre cada miembro**: un miembro que el principal no puede leer
  se omite del recorrido, sin decir que existe. El group no otorga nada que
  la ruta directa del miembro negaría.
- El **canal de confianza** (trust) se aplica igual que en el resto de la
  plataforma: los bytes que un miembro sirve pasan por su propio canal, y
  lo que el canal oculta no aparece en el listado del group.
- El **namespace reservado** del group (`config_settings.namespaces`) se
  consulta antes que los miembros, y se juzga sobre el **namespace de la
  colección** (el primer segmento de `namespace.name`): una colección bajo un
  namespace reservado no se sirve desde ningún upstream del group. La reserva
  es la del group **consultado**: un group anidado se aplana en sus hojas
  antes de consultarse, y **sus propias reservas no se consultan** —la línea
  que se anida no añade ni quita namespaces reservados.

## 5. Límites declarados

- La identidad de una versión se contrasta con el **digest** del artefacto y
  con las **firmas** que declara el miembro, que es lo que el dialecto
  ofrece. Dos miembros que declaran la misma versión con los mismos bytes y
  las mismas firmas no se distinguen por esa vía; sus **dependencias** no se
  contrastan entre miembros, y las que se sirven son las del miembro dueño
  (las que declara el upstream en el caso de un miembro *proxy*, y las que
  lleva el `MANIFEST.json` del artefacto en el caso de un miembro *hosted*).
- El **tamaño** del artefacto tampoco se contrasta entre miembros: dos
  miembros que declaran el mismo digest con tamaños distintos son la misma
  versión para el group. El digest es lo que dice qué bytes son los de la
  versión.
- El listado de versiones de un miembro *proxy* se lee **entero**, página a
  página: el group pregunta con su **propio tamaño de página** (100
  versiones) y sigue la página que el upstream **nombra** en `links.next`,
  con su tamaño y su desplazamiento; si el upstream no nombra página
  siguiente, el group avanza por las entradas que la página anterior llevó.
  La página que nombra el upstream tiene que **continuar** la que el group
  leyó: una página que se solapa repetiría entradas y una que empieza
  después las perdería, y el group rechaza el listado con un `502` en lugar
  de leerlo dos veces o de saltarse un trozo.
- El **conteo** que declara el upstream significa dos cosas en el dialecto: el
  **total** de la colección (lo que declara un servidor Galaxy de la API v3 de
  collections) o el **tamaño de la ventana** que sirve la página (lo que
  sirve este release). El group no elige: contrasta **lo que leyó con lo que
  el upstream declara** y solo rechaza el listado cuando el upstream declara
  **más** versiones de las que el group leyó; un conteo menor que lo leído es
  la ventana de una página y no una contradicción. El conteo que se conserva
  es el de la **primera** página: un conteo que crece mientras el group lee
  es un upstream que publica, no uno que se contradice.
- El group es **fiel a lo que el miembro declara**: no reinterpreta el
  conteo de un upstream ni lo corrige. Un upstream que declara un **conteo
  de ventana** (el tamaño de la página que sirvió) y **no nombra página
  siguiente** **no se puede distinguir** de uno que declara el **total** de
  la colección, porque el dialecto usa el mismo campo para las dos cosas.
  Contra ese upstream el group **sirve lo que leyó**, y no es peor que
  leer ese upstream sin group: el group tampoco inventa versiones que el
  upstream no declaró. **Ninguna superficie del release se inventa esa
  forma**: las del release emiten `links.next` mientras queden versiones, y
  el *proxy* reenvía la declaración del upstream tal cual. Solo la produce
  un upstream de **terceros que se contradice a sí mismo**: dice que su
  ventana es su colección y, a la vez, que no hay página después.
- El `meta.count` que el group publica es el **tamaño de la ventana que
  sirvió**, y no el total de la colección que compone: en el dialecto
  `ansible-galaxy-v3` ese campo significa el total, y el release lo publica
  con la convención de la ventana —la misma que usa su superficie *hosted*—.
  El cliente real `ansible-galaxy` 2.19.x **no lo lee** (pagina por
  `links.next`), de modo que la diferencia no le afecta; un cliente que lo
  leyera obtendría el conteo de la página que tiene delante, y no el de la
  colección.
- Sin **evidencia de completitud** no se sirve un listado parcial, y la
  evidencia que el group exige es una de estas dos: un **conteo** declarado
  por el upstream o una **página siguiente** nombrada por él. Cuando el
  upstream no declara conteo y no nombra página siguiente, el group solo
  puede servir la página si está **corta** (menos entradas de las que
  pidió): una página **llena** no prueba que sea la última, y el listado se
  rechaza con un `502`. Ese rechazo tiene **dos excepciones**, y son
  exactamente las dos que el código aplica:
  - la página **llena** que el **upstream nombró** —la que se alcanzó
    siguiendo su `links.next`— **se sirve** con un `200`: una página que el
    upstream enumeró y nombró es el final de lo que enumeró. El `502` solo
    salta en la página que el group pidió **por su cuenta**;
  - un **conteo declarado** sin página siguiente **se sirve** como
    **listado entero**: cuando el conteo es el **tamaño de la ventana** que
    el upstream sirvió —igual a lo que el group leyó— el group no tiene
    forma de distinguirlo de un total, y lo que leyó se sirve. Un conteo que
    declara **más** versiones de las que el group leyó no describe un listado
    entero, y se rechaza con un `502`.
- Un listado que el group no puede leer entero —porque el conteo declarado
  declara más versiones de las que el group leyó, porque el upstream dice que
  quedan más y no sirve ninguna, o porque se agotan las 20 páginas del
  presupuesto— se rechaza con un `502`, en lugar de servir un listado
  recortado: el cliente resolvería contra un conjunto de versiones que no es
  el del upstream.
- El upstream de un miembro *proxy* es el que ese miembro declara: el group
  no consulta a `galaxy.ansible.com` por su cuenta.

## 6. Cómo se verificó

La suite [`tests/hsp376_galaxy_group.rs`](../../tests/hsp376_galaxy_group.rs)
usa el **cliente real** (`ansible-galaxy` 2.19.x, en `GALAXY_BIN` o en el
`PATH`) contra un upstream de laboratorio. La evidencia se separa en dos: lo
que demuestra el **cliente** y lo que demuestra la **superficie** (el hilo
del dialecto).

### Evidencia del cliente

1. el cliente construye con `collection build` una colección propia que
   declara una dependencia, la publica contra el miembro *hosted* y la
   instala con `collection install` a través del group; la dependencia la
   resuelve contra el mismo servidor y la instala el miembro *proxy*;
2. `collection verify` compara lo instalado con lo que la superficie sirve y
   sale con «Successfully verified»;
3. un `collection publish` contra el group es un `405`: el group no publica.

### Evidencia de la superficie (el hilo del dialecto)

4. la cabecera `x-hodei-resolved-from` dice qué miembro respondió de cada
   versión: la propia la responde el miembro *hosted* y la dependencia el
   miembro *proxy*;
5. una versión que dos miembros declaran con **distinto digest** es un
   `409`, y con **distintas firmas** también; el **listado** de esa
   colección se sirve, y la versión aparece **una sola vez**;
6. dos miembros que declaran la misma versión con la **misma** identidad no
   son una colisión: la versión es del **primer** miembro de la precedencia
   (`x-hodei-resolved-from`) y sale **una sola vez** en el listado;
7. un miembro cuyo upstream **deja de responder** o **rechaza** la petición
   detiene la resolución con un `502`: el group no contesta con la versión
   de otro miembro;
8. un listado que el group no puede leer entero —el conteo que el upstream
   declara no cuadra con las entradas que sirvió, o una página vacía con más
   versiones por delante— se rechaza con un `502`, en lugar de servir un
   listado recortado;
9. un listado de **varias páginas** se sirve bajo las **dos** convenciones
   del conteo (el total de la colección y el tamaño de la ventana), y las
   páginas que el group pide **no se solapan**;
10. un listado **sin evidencia de que termina** (una página llena y ningún
    conteo declarado) se rechaza con un `502`;
11. la página **llena** que el upstream **nombró** —la que se alcanzó por su
    `links.next`— se sirve con un `200`: el `502` solo salta en la página que
    el group pidió por su cuenta;
12. un group **anidado** se aplana en sus hojas: el listado del group que lo
    contiene se sirve entero y la cabecera `x-hodei-resolved-from` nombra a
    la **hoja**, no al group anidado;
13. el `meta.count` que el group publica es el **tamaño de la ventana que
    sirvió**: con una ventana de una versión de una colección de tres, el
    conteo que se publica es `1`, y no el total.

Las pruebas del hilo del dialecto **no piden el cliente**: corren contra el
mismo laboratorio sin `ansible-galaxy` instalado. Las que sí lo usan fallan
sin `ansible-galaxy` 2.19.x, no se saltan en verde.
