#!/bin/bash
# Prueba de que un disco restaurado por PartShield arranca.
#
#   iso/test/restore-boot-test.sh [DIRECTORIO_DE_TRABAJO]
#
# 1. Crea un disco arrancable por UEFI: ESP (FAT32) + Debian mínimo en Btrfs.
# 2. Lo copia y lo restaura con el motor de PartShield (el mismo de la
#    interfaz) en las dos variantes, sobre discos del mismo tamaño y mayores:
#      por-particiones-igual, por-particiones-mayor  (tabla + ESP + Btrfs)
#      un-archivo-igual, un-archivo-mayor            (disco entero en raw)
# 3. Arranca en QEMU el original (control) y los cuatro restaurados.
#
# Necesita root, Docker, loop devices y unos 20 GiB libres. Solo toca
# imágenes de disco del directorio de trabajo, nunca discos reales.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)
WORK=${1:-$ROOT/iso/out/restore-boot}
mkdir -p "$WORK"
WORK=$(readlink -f "$WORK")
KVM=()
[ -e /dev/kvm ] && KVM=(--device /dev/kvm)

echo "==> 1. Disco arrancable"
docker run --rm --privileged -v "$WORK:/work" \
    -v "$HERE/restore-boot/make-disk.sh:/make-disk.sh:ro" debian:trixie bash /make-disk.sh | tail -1

echo "==> 2. Copia y restauración con PartShield"
# En un kernel que no monta FAT (algunos contenedores) la ESP y el disco en
# un archivo salen «Invalid» porque el paso de montaje falla: aquí importa
# que se restauren y arranquen.
if ! (cd "$ROOT" && PARTSHIELD_BOOT_E2E_DIR="$WORK" \
    cargo test -q -p partshield-gui restore_images_for_boot_test -- --nocapture) \
    >"$WORK/restaurar.log" 2>&1; then
    grep -E "^(restaurado|copia)|panicked|Err" -A3 "$WORK/restaurar.log" | cut -c1-1500
    echo "FALLO: la copia o la restauración no terminaron (ver $WORK/restaurar.log)"
    exit 1
fi
grep -E "^(restaurado|copia)" "$WORK/restaurar.log"

echo "==> 3. Arranque en QEMU"
docker run --rm "${KVM[@]}" -v "$WORK:/work" \
    -v "$HERE/restore-boot/qemu.sh:/qemu.sh:ro" debian:trixie \
    bash /qemu.sh src por-particiones-igual por-particiones-mayor un-archivo-igual un-archivo-mayor
