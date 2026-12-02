#!/bin/sh
# Lo que abre «ddrescue: disco que falla» en el menú Herramientas: explica
# cómo se usa y deja una consola de root. ddrescue no tiene menús.
cat <<'TXT'

  ddrescue: sacar una imagen de un disco que da errores de lectura

  Copia primero todo lo que se lee bien y deja lo difícil para el final.
  El archivo de mapa apunta por dónde va: con él se puede parar y seguir.

    1. Mira qué disco es el que falla y dónde vas a guardar la imagen:
         lsblk -o NAME,SIZE,MODEL,SERIAL,FSTYPE,MOUNTPOINTS

    2. Monta el disco de destino (otro disco, con sitio de sobra):
         mount /dev/sdX1 /mnt

    3. Primera pasada, sin insistir en lo que falla:
         ddrescue -d -n /dev/sdY /mnt/disco.img /mnt/disco.map

    4. Segunda pasada, reintentando tres veces lo que quedó:
         ddrescue -d -r3 /dev/sdY /mnt/disco.img /mnt/disco.map

  /dev/sdY es el disco que falla: solo se lee. La imagen y el mapa van al
  destino. Después, PartShield puede copiar y comprobar esa imagen:
         partshield backup --mode raw --dest /mnt/copias /mnt/disco.img

  Escribe «exit» para volver a PartShield.

TXT
lsblk -o NAME,SIZE,MODEL,SERIAL,FSTYPE,MOUNTPOINTS 2>/dev/null
echo
exec "${SHELL:-/bin/bash}"
