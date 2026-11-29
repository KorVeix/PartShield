#!/bin/bash
# Dentro de un contenedor Debian 13 con privilegios: crea /work/src.img, un
# disco GPT arrancable por UEFI con ESP (FAT32) y Debian mínimo en un Btrfs
# (subvolumen @). Al arrancar escribe PARTSHIELD_BOOT_OK por el puerto serie.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends debootstrap fdisk dosfstools mtools \
    btrfs-progs grub-efi-amd64-bin grub-common ca-certificates >/dev/null

IMG=/work/src.img
rm -f "$IMG" && truncate -s 3G "$IMG"
printf 'label: gpt\n,200M,U\n,,L\n' | sfdisk -q "$IMG"
# Cada partición a su loop por desplazamiento: no depende de partscan.
part() { # part N → loop
    local line start size
    line=$(sfdisk -d "$IMG" | grep "^$IMG$1 ")
    start=$(sed -E 's/.*start= *([0-9]+).*/\1/' <<<"$line")
    size=$(sed -E 's/.*size= *([0-9]+).*/\1/' <<<"$line")
    losetup -f --show --offset $((start * 512)) --sizelimit $((size * 512)) "$IMG"
}
ESP=$(part 1); ROOT=$(part 2)
trap 'umount -R /mnt 2>/dev/null; losetup -d "$ESP" "$ROOT" 2>/dev/null' EXIT
mkfs.vfat -I -F 32 -n ESP "$ESP" >/dev/null
mkfs.btrfs -q -L raiz "$ROOT"
mount "$ROOT" /mnt && btrfs -q subvolume create /mnt/@ && umount /mnt
mount -o subvol=@ "$ROOT" /mnt

debootstrap --variant=minbase \
    --include=linux-image-amd64,systemd-sysv,udev,btrfs-progs,initramfs-tools,zstd \
    trixie /mnt http://deb.debian.org/debian >/work/debootstrap.log 2>&1 \
    || { tail -20 /work/debootstrap.log; exit 1; }

UUID=$(blkid -s UUID -o value "$ROOT")
echo "UUID=$UUID / btrfs subvol=@ 0 0" > /mnt/etc/fstab
echo partshield-prueba > /mnt/etc/hostname
cat > /mnt/etc/systemd/system/partshield-marca.service <<UNIT
[Unit]
Description=Marca de arranque para la prueba de restauracion
[Service]
Type=oneshot
ExecStart=/bin/sh -c 'echo PARTSHIELD_BOOT_OK uuid=$UUID > /dev/ttyS0'
[Install]
WantedBy=multi-user.target
UNIT
ln -s ../partshield-marca.service /mnt/etc/systemd/system/multi-user.target.wants/

KERNEL=$(basename "$(ls /mnt/boot/vmlinuz-* | head -1)")
INITRD=initrd.img-${KERNEL#vmlinuz-}
if [ ! -f "/mnt/boot/$INITRD" ]; then
    for d in proc sys dev; do mount --bind /$d /mnt/$d; done
    chroot /mnt update-initramfs -c -k "${KERNEL#vmlinuz-}" >/dev/null
    for d in proc sys dev; do umount /mnt/$d; done
fi

# GRUB autocontenido en la ESP: busca el Btrfs por su UUID. Si la
# restauración no devuelve ese UUID, no arranca.
cat > /tmp/grub.cfg <<CFG
set timeout=0
search --no-floppy --fs-uuid --set=root $UUID
linux /@/boot/$KERNEL root=UUID=$UUID rootflags=subvol=@ console=ttyS0 rw
initrd /@/boot/$INITRD
boot
CFG
grub-mkstandalone -O x86_64-efi -o /tmp/BOOTX64.EFI \
    --modules="part_gpt btrfs search search_fs_uuid linux normal zstd gzio" \
    "boot/grub/grub.cfg=/tmp/grub.cfg"
mmd -i "$ESP" ::/EFI ::/EFI/BOOT
mcopy -i "$ESP" /tmp/BOOTX64.EFI ::/EFI/BOOT/BOOTX64.EFI
sync
echo "DISCO_LISTO uuid=$UUID kernel=$KERNEL"
