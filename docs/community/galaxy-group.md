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
- El listado de las versiones de una colección
  (`/api/v3/collections/{ns}/{name}/versions/`) es la **unión** de lo que
  declaran los miembros: una colección de la cuenta y una colección de un
  upstream están las dos en el listado, y cada versión la sirve su miembro.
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

El repositorio se declara con el formato `galaxy` y el modo `group`, con la
lista ordenada de sus miembros en `config_settings.group`:

```json
{
  "key": "galaxy-all",
  "format": "galaxy",
  "group": {
    "members": ["galaxy-owned", "galaxy-upstream"]
  }
}
```

El **orden es la precedencia**: se consulta a los miembros en ese orden. Los
miembros pueden ser repositorios *hosted* y *proxy* de la misma cuenta (un
group puede contener otros groups, hasta `MAX_DEPTH` niveles).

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
- **No deja que un upstream impersone a la cuenta.** Una colección que un
  repositorio *hosted* de la cuenta ya tiene es **reservada**: los miembros
  *proxy* del group no aportan nada para ella, ni en vivo ni desde la caché,
  y el upstream ni siquiera se consulta. La reserva manda sobre la
  precedencia de todos los miembros *proxy*.
- **No falla abierto.** Un miembro que falla (el upstream no responde, la
  red no está) **detiene** la resolución: la respuesta dependería del estado
  de salud de los miembros, y una resolución que cambia con la salud de un
  miembro es una resolución que mezcla. El error del miembro es el que se
  contesta, y **no** se sustituye por la versión de otro miembro.
- **No compone identidades que se contradicen.** Si dos miembros declaran la
  misma versión con **distinto digest** o con **distintas firmas**, el group
  contesta **409** en lugar de elegir uno: los bytes de una versión no
  pueden depender de qué miembro respondió.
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
  namespace reservado no se sirve desde ningún upstream del group.

## 5. Límites declarados

- La identidad de una versión se contrasta con el **digest** del artefacto y
  con las **firmas** que declara el miembro, que es lo que el dialecto
  ofrece. Dos miembros que declaran la misma versión con los mismos bytes y
  las mismas firmas no se distinguen por esa vía; sus **dependencias** no se
  contrastan entre miembros, y las que se sirven son las del miembro dueño
  (las que declara el upstream en el caso de un miembro *proxy*, y las que
  lleva el `MANIFEST.json` del artefacto en el caso de un miembro *hosted*).
- El listado de versiones de un miembro *proxy* se lee **página a página**
  (hasta 20 páginas de 100 versiones): un upstream que declara más versiones
  de las que el group lee se rechaza con un `502` en lugar de servir un
  listado recortado.
- El upstream de un miembro *proxy* es el que ese miembro declara: el group
  no consulta a `galaxy.ansible.com` por su cuenta.

## 6. Cómo se verificó

La suite [`tests/hsp376_galaxy_group.rs`](../../tests/hsp376_galaxy_group.rs)
usa el **cliente real** (`ansible-galaxy` 2.19.x, en `GALAXY_BIN` o en el
`PATH`) contra un upstream de laboratorio:

1. el cliente construye con `collection build` una colección propia que
   declara una dependencia, la publica contra el miembro *hosted* y la
   instala con `collection install` a través del group; la dependencia la
   resuelve contra el mismo servidor y la instala el miembro *proxy*;
2. `collection verify` compara lo instalado con lo que la superficie sirve y
   sale con «Successfully verified»;
3. la cabecera `x-hodei-resolved-from` dice qué miembro respondió de cada
   versión: la propia la responde el miembro *hosted* y la dependencia el
   miembro *proxy*;
4. una versión que dos miembros declaran con **distinto digest** es un
   `409`, y con **distintas firmas** también;
5. un miembro cuyo upstream **deja de responder** o **rechaza** la petición
   detiene la resolución con un `502`: el group no contesta con la versión
   de otro miembro;
6. un `collection publish` contra el group es rechazado: el group no
   publica.

La suite del cliente exige el cliente: sin `ansible-galaxy` 2.19.x
**falla** diciendo que falta, no se salta en verde.
