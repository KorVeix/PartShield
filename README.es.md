<p align="center">
  <img src="assets/logo.svg" width="112" alt="">
</p>

<h1 align="center">PartShield</h1>

<p align="center">
  <strong>Copias de seguridad que se restauran y se comprueban antes de darlas por buenas.</strong>
</p>

<p align="center">
  <a href="https://partshield.io"><img src="https://img.shields.io/badge/web-partshield.io-1f7a57" alt="partshield.io"></a>
  <img src="https://img.shields.io/badge/Rust-1f7a57?logo=rust&logoColor=white" alt="Rust">
  <img src="https://img.shields.io/badge/Debian_13-live_USB-1f7a57?logo=debian&logoColor=white" alt="Debian 13">
  <img src="https://img.shields.io/badge/Secure_Boot-s%C3%AD-1f7a57" alt="Secure Boot">
  <a href="LICENSE"><img src="https://img.shields.io/badge/licencia-GPL--3.0-1f7a57" alt="GPL-3.0"></a>
  <a href="https://github.com/KorVeix/PartShield/actions/workflows/ci.yml"><img src="https://github.com/KorVeix/PartShield/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <img src="https://img.shields.io/badge/estado-en_desarrollo-9a5b00" alt="En desarrollo">
</p>

<p align="center">
  <a href="README.md">English</a> · <strong>Español</strong>
</p>

<p align="center">
  <img src="assets/capturas/inicio.png" width="720" alt="Pantalla de inicio de PartShield">
</p>

---

## Estado: 0.1 alfa

> **Alfa.** No uses todavía PartShield como única copia. Antes de copiar una
> partición NTFS, apaga Windows del todo (`shutdown /s /t 0`): la hibernación
> y el inicio rápido dejan el NTFS sin cerrar, y PartShield no dará esa copia
> por comprobada.

**Qué hace hoy**

- Copia un disco entero o las particiones que elijas desde el USB: Btrfs con
  `btrfs send`, el resto sector a sector, y la tabla de particiones.
- Comprueba cada copia restaurándola en un espacio temporal: estructura,
  montaje en solo lectura y comparación con el original. Una imagen de disco
  entero se comprueba partición a partición.
- Avisa de un NTFS sin cerrar y de BitLocker antes de copiar, y nunca da esas
  copias por comprobadas. Lo mismo con un ext3 o ext4 que no se cerró (Linux
  hibernado o apagado a la fuerza): avisa, copia y lo deja en ámbar, no en rojo.
- Restaura un disco entero desde la interfaz: eliges la copia, eliges el
  disco y confirmas con su modelo y número de serie. Vale para una copia
  hecha por particiones y para un disco entero en un solo archivo, también
  sobre un disco mayor, y sobre uno menor si la última partición es un Btrfs
  cuyos datos caben.
- Restaura particiones y subvolúmenes sueltos desde la línea de órdenes
  (`partshield restore`, `restore-layout`).
- Lleva un menú «Herramientas» en el USB: GParted para las particiones, y
  TestDisk, PhotoRec y ddrescue para recuperar datos.

**Qué no hace todavía**

- **Progreso en todos los pasos.** La barra cuenta bytes al copiar, al
  restaurar y al comparar, pero no durante `fsck`, `btrfs check` y
  `btrfs scrub`: ahí espera. El tamaño de un `btrfs send` no se sabe de
  antemano, así que ese tramo se estima por el espacio usado.
- **Imágenes de bloques usados.** La copia sector a sector copia también el
  espacio libre: un NTFS medio vacío tarda lo mismo que uno lleno.
- **Desbloquear LUKS.** Una partición cifrada se copia tal cual, cifrada, y
  no se puede comprobar por dentro.

Está previsto para la 0.2: mira la [hoja de ruta](ROADMAP.md).

## Por qué

Una copia no está hecha hasta que se ha restaurado.

PartShield nace de un fallo real: partclone copiaba sistemas Btrfs con
`BLOCK_GROUP_TREE` y los daba por buenos, pero no montaban porque el
`chunk_root` nunca se había copiado
([partclone#303](https://github.com/Thomas-Tsai/partclone/issues/303),
[rescuezilla#672](https://github.com/rescuezilla/rescuezilla/issues/672)).
Tres copias «correctas» que no servían para nada.

Por eso PartShield no se fía de que la copia termine sin errores. La restaura
aparte, la monta, la compara con el original y solo entonces dice si vale.

## Cómo se usa

Arranca el USB de PartShield (Debian 13 con Secure Boot, sin escritorio: solo
la aplicación) y haz la copia en tres pasos.

| | |
| --- | --- |
| **1 · Qué copiar** | El disco entero o solo las particiones que quieras, con casillas. |
| **2 · Dónde** | Otro disco, por ejemplo un USB. No se borra nada de lo que haya. |
| **3 · Empezar** | Una barra mientras se copia y se comprueba. |

<p align="center">
  <img src="assets/capturas/copia.png" width="720" alt="Elegir qué copiar y dónde">
</p>

Al final, una de tres respuestas:

| | Resultado | Qué significa |
| --- | --- | --- |
| 🟢 | **Copia comprobada** | Se ha restaurado aparte y coincide con el original. Se puede restaurar. |
| 🟡 | **Sin comprobar del todo** | No falló nada, pero algún paso no se pudo hacer. Mira cuál antes de fiarte. |
| 🔴 | **No vale** | Algo falló. No confíes en esta copia. |

<p align="center">
  <img src="assets/capturas/resultado.png" width="720" alt="Resultado: copia comprobada">
</p>

El interruptor **Avanzado** enseña todo lo demás: superbloque, features,
modos de copia seguros, subvolúmenes y cada comando que se ejecuta.

«Salir a la consola» cierra la interfaz y te deja en una consola de texto.
Para volver a abrirla, escribe allí `partshield-gui`. No salgas ni cambies
de consola durante una copia o una restauración: espera a que termine.

## Cómo comprueba

Cada copia pasa cinco pasos. Solo es **válida** si pasan los cinco.

| Paso | Btrfs (`btrfs send`) | Resto (sector a sector) |
| --- | --- | --- |
| **restaurar** | `btrfs receive` en un Btrfs temporal, con el hash de cada stream comprobado antes | Se escribe la imagen en un archivo temporal |
| **estructura** | `btrfs check --readonly` | El fsck de su sistema de archivos en solo lectura (ext4, vfat, exFAT, XFS, NTFS) |
| **montaje** | Se monta en solo lectura | Se monta en solo lectura |
| **comparación** | Scrub y mismo árbol que el original: tipos, tamaños, permisos, propietarios y enlaces | Idéntica bit a bit al dispositivo |
| **muestra** | BLAKE3 de una muestra de archivos contra el original | Se releen 64 trozos del origen y se comparan |

Cada comando externo se muestra antes de ejecutarse y queda en el informe
(JSON y HTML, firmable con ed25519) que se guarda junto a la copia.

## Línea de órdenes

La GUI y la CLI usan el mismo motor.

```sh
cargo build --release
sudo target/release/partshield inspect /dev/nvme0n1p2

# Copia de varios subvolúmenes con tabla de particiones, ESP y UUID
sudo target/release/partshield backup --subvol @=/ --subvol @home=/home --layout \
    --dest /mnt/usb/copias --keep-snapshot

# Incremental sobre una copia anterior válida
sudo target/release/partshield backup /home --dest /mnt/usb/copias --keep-snapshot \
    --parent /mnt/usb/copias/home-AAAAMMDD-HHMMSS.report.json

# Imagen sector a sector de una partición desmontada
sudo target/release/partshield backup --mode raw /dev/sdb2 --dest /mnt/usb/copias

# Volver a verificar y restaurar
sudo target/release/partshield verify --report /mnt/usb/copias/home-XXXX.report.json
sudo target/release/partshield restore --report /mnt/usb/copias/home-XXXX.report.json \
    --to /mnt/nuevo --as home
```

`partshield --help` lista el resto: `restore-layout` y `verify-report`.

## Desarrollo

```sh
cargo fmt --check && cargo clippy --all-targets && cargo test

# Puertas de punta a punta: root y loop devices, nunca discos reales
sudo PARTSHIELD_SANDBOX=1 PARTSHIELD_E2E=1 cargo test --test e2e --test raw_e2e --test multi_e2e
sudo PARTSHIELD_SANDBOX=1 PARTSHIELD_GUI_E2E=1 cargo test -p partshield-gui
```

Con `PARTSHIELD_SANDBOX=1`, PartShield se niega a tocar cualquier `/dev/` que
no sea un loop device. Antes de contribuir, lee [CONTRIBUTING.md](CONTRIBUTING.md) (en inglés).

| Carpeta | Qué hay |
| --- | --- |
| `crates/core` | El motor: detección, send, raw, verificación e informes |
| `crates/cli` | La línea de órdenes |
| `crates/gui` | La interfaz (GTK 4 + libadwaita) |
| `iso` | El live USB con live-build, y sus pruebas de arranque en QEMU |
| `web` | partshield.io |

## Hoja de ruta

Lo que viene (porcentaje real, LUKS, interfaz en inglés…) está en
[ROADMAP.md](ROADMAP.md) (en inglés).

## Licencia

[GPL-3.0 o posterior](LICENSE).
