# Group de Conan 2

Un repositorio de formato `conan` en modo **group** es una lista ordenada de
miembros (hosted y proxy) detrás de un solo remote de Conan 2. El cliente
(`conan` 2.x) resuelve contra ese remote y el servicio decide qué miembro
responde de cada pregunta.

Esta página es la referencia de uso de ese modo. La gramática del dialecto
vive en [`crates/hodei-catalog/src/conan.rs`](../../crates/hodei-catalog/src/conan.rs)
y sus efectos en [`src/handlers/conan.rs`](../../src/handlers/conan.rs).

## 1. Qué resuelve el group

La regla de lectura del group es la **identidad de la revisión**:

> Una **recipe revision** (`rrev`) pertenece al **primer miembro que la
> declara**. La receta, sus `package_id`, sus package revisions (`prev`) y
> sus bytes los sirve ese miembro y solo ese miembro.

Consecuencias, que son el contrato entero:

- Un `rrev` de un miembro **nunca** se compone con un `prev` de otro: el
  espacio de paquetes de una revisión es el de su dueño.
- El listado de una referencia (`/v2/conans/{ref}/revisions`) es la **unión**
  de lo que declaran los miembros: una receta de la cuenta y una receta de
  un upstream están las dos en el listado, y cada una la sirve su miembro.
- El cliente que ya resolvió una revisión la vuelve a pedir por su `rrev` o
  por su `prev`: el group responde con el **mismo** miembro y con los mismos
  bytes, de modo que un lockfile sigue siendo válido. Un `conan lock create`
  contra el group lleva la `rrev` que el miembro dueño declara, y el
  `conan install --lockfile` resuelve esa misma revisión.
- El `latest` del group es la revisión más reciente de la unión, con el
  tiempo que el miembro que la posee declara.

## 2. Cómo se declara el repositorio

El repositorio se declara con el formato `conan` y el modo `group`, con la
lista ordenada de sus miembros en `settings.group`:

```json
{
  "name": "conan-all",
  "format": "conan",
  "mode": "group",
  "settings": {
    "group": {
      "members": ["conan-owned", "conan-upstream"]
    }
  }
}
```

Los miembros tienen que ser **del mismo formato** que el group: un miembro
de otro formato hace que el group no se resuelva.

El **orden es la precedencia**: se consulta a los miembros en ese orden. Los
miembros pueden ser repositorios *hosted* y *proxy* de la misma cuenta (un
group puede contener otros groups, hasta `MAX_DEPTH` niveles).

El remote del cliente es el del group:

```sh
conan remote add hodei http://127.0.0.1:8080/conan/conan-all
conan remote login hodei alice -p "$TOKEN"
conan install --requires=owned/1.0.0@hodei/stable -r hodei
```

## 3. Lo que el group **no** hace

- **No publica.** Un `conan upload` contra el group es un `405`: se publica
  contra el miembro *hosted*, nunca contra el group.
- **No ejecuta recetas.** Como el proxy, el service no evalúa ninguna
  receta: el `package_id` lo calcula el cliente, en su máquina.
- **No deja que un upstream impersone a la cuenta.** Una referencia que un
  repositorio *hosted* de la cuenta ya tiene es **reservada**: los miembros
  *proxy* del group no aportan nada para ella, ni en vivo ni desde la caché,
  y el upstream ni siquiera se consulta. La reserva manda sobre la
  precedencia de todos los miembros *proxy*.
- **No falla abierto.** Un miembro que falla (el upstream no responde, la
  red no está) **detiene** la resolución: la respuesta dependería del estado
  de salud de los miembros, y una resolución que cambia con la salud de un
  miembro es una resolución que mezcla. El error del miembro es el que se
  contesta.
- **No compone identidades que se contradicen.** Si dos miembros declaran la
  misma revisión con **ficheros distintos**, el group contesta **409** en
  lugar de elegir uno: los bytes de una revisión no pueden depender de qué
  miembro respondió.

## 4. Permisos y aislamiento

- La decisión de Cedar se toma sobre el **group** (`DownloadAsset` sobre su
  HRN) y **sobre cada miembro**: un miembro que el principal no puede leer
  se omite del recorrido, sin decir que existe. El group no otorga nada que
  la ruta directa del miembro negaría.
- El **canal de confianza** (trust) se aplica igual que en el resto de la
  plataforma: los bytes que un miembro sirve pasan por su propio canal, y
  lo que el canal oculta no aparece en el listado del group.
- El **namespace reservado** del group (`config_settings.namespaces`) se
  consulta antes que los miembros: una ruta bajo un namespace reservado no
  se sirve desde ningún upstream del group.

## 5. Límites declarados

- La identidad de una revisión se contrasta con la **instantánea de sus
  ficheros** (los nombres y los tamaños que el dialecto declara), que es lo
  que el dialecto ofrece. Dos miembros que declaran la misma revisión con
  los mismos ficheros y distinto contenido no se distinguen por esa vía.
- El group **no** consulta a ConanCenter: el upstream es el que cada
  miembro *proxy* declare.
- El alcance del modo *proxy* (upstream, credenciales, caché y egress) está
  en [`conan-proxy.md`](conan-proxy.md); el group reutiliza ese camino sin
  cambiarlo.
