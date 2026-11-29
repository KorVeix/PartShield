#!/bin/bash
# Dentro de un contenedor Debian 13: arranca por UEFI cada imagen de /work
# dada y espera la marca PARTSHIELD_BOOT_OK en el puerto serie.
set -uo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq && apt-get install -y -qq --no-install-recommends qemu-system-x86 ovmf >/dev/null
if [ -e /dev/kvm ]; then ACCEL=(-accel kvm -cpu host); TIMEOUT=300
else ACCEL=(-accel tcg -cpu max); TIMEOUT=${BOOT_TIMEOUT:-1200}; fi
OVMF=/usr/share/OVMF
fail=0
for name in "$@"; do
    img=/work/$name.img log=/work/boot-$name.log
    [ -f "$img" ] || { echo "FALLO  $name: no existe $img"; fail=1; continue; }
    cp $OVMF/OVMF_VARS_4M.fd /tmp/vars.fd
    : > "$log"
    timeout $((TIMEOUT + 60)) qemu-system-x86_64 -machine q35 "${ACCEL[@]}" -m 1024 -smp 2 \
        -drive if=pflash,format=raw,unit=0,readonly=on,file=$OVMF/OVMF_CODE_4M.fd \
        -drive if=pflash,format=raw,unit=1,file=/tmp/vars.fd \
        -drive file="$img",format=raw,if=virtio \
        -display none -serial file:"$log" -no-reboot &
    pid=$! start=$SECONDS
    while kill -0 $pid 2>/dev/null && [ $((SECONDS - start)) -lt $TIMEOUT ]; do
        grep -qa PARTSHIELD_BOOT_OK "$log" && break
        sleep 5
    done
    kill $pid 2>/dev/null; wait $pid 2>/dev/null
    line=$(grep -a PARTSHIELD_BOOT_OK "$log" | tail -1 | tr -d '\r')
    if [ -n "$line" ]; then
        echo "OK     $name ($((SECONDS - start))s): $line"
    else
        echo "FALLO  $name: no arrancó en $((SECONDS - start))s (últimas líneas del serie:)"
        tail -5 "$log" | tr -d '\r' | sed 's/^/        /'
        fail=1
    fi
done
exit $fail
