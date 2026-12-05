# El arnés de medición del contrato de Hugging Face

Este directorio mide **qué pide el cliente real** a la superficie de Hodei
cuando publica un modelo. No prueba Hodei: **mide al cliente**, contra un
servidor de eco que registra cada petición.

El contrato que sale de aquí está en
[`docs/community/hf-hosted-contract.md`](../../docs/community/hf-hosted-contract.md)
y la corrida, con sus verificaciones, en
[`evidence/hf-hosted-contract-hsp369.txt`](../../evidence/hf-hosted-contract-hsp369.txt).

## Cómo se ejecuta

```bash
./uat/hf-contract/measure.sh
```

Requiere el cliente real en
`/var/mnt/DiscoAgentic/tools/hf-toolchain/bin/hf` (`huggingface_hub` 1.2.3).
El `hf` del `PATH` es un envoltorio roto y **no** se usa.

Todo se escribe bajo `target/hf-contract/` (ignorado por git): la
transcripción, la caché del cliente, los modelos de prueba y la salida de
cada comando. Nada se escribe en `/tmp`.

## Las seis corridas

| Corrida | Qué mide |
| --- | --- |
| `c1-create` | La creación del repositorio: el cuerpo y la forma de la `url` de la respuesta |
| `c2-lfs` | La publicación en LFS y la lectura por commit |
| `c3-big` | Un fichero de 32 MiB: si el cliente lo parte o lo sube entero |
| `c4-regular` | El modo regular: el contenido viaja dentro del commit |
| `c5-noxet` | Las transferencias que ofrece el cliente con Xet desactivado |
| `c6-xet` | Qué pide el cliente cuando el servidor elige `xet` |

Cada corrida arranca su propio servidor de eco, con su propio `HF_HOME` y su
propio `HOME`, y con la caché del cliente **vacía**: nada se lee ni se escribe
fuera del directorio de trabajo, y una corrida no puede ver lo que dejó otra.

## Los ficheros

- `echo_hub.py`: el servidor de eco. Registra método, camino, cabeceras y
  cuerpo de cada petición, y responde lo mínimo para que el cliente avance.
  `ECHO_FAIL=preupload=403,put=500` fuerza un fallo en una ruta.
- `measure.sh`: las seis corridas.
- `summary.py`: una línea por petición.
- `render_contract.py`: genera las tablas del documento de contrato desde la
  transcripción, para que el documento **se derive** del artefacto.

## La regla de la evidencia

Un `exit 0` del cliente **no** es evidencia. La evidencia de una descarga
son **las dos** cosas: el `sha256` de lo instalado es el de lo publicado, **y**
el `GET` de los bytes está en la transcripción.

Una corrida dio `exit 0` instalando ficheros de 0 bytes y sin un solo `GET`:
el cliente da la descarga por buena cuando el tamaño declarado coincide con
lo ya descargado, y no pide los bytes. Desde entonces el resumen imprime el
cuerpo de cada respuesta, y el grabador no se cae por un cuerpo grande.
