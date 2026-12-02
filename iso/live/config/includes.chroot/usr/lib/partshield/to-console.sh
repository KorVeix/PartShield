#!/bin/sh
# ExecStopPost de partshield-gui.service: la interfaz ya no está en pantalla.
#
# Deja la pantalla en la consola 1 y dice cómo volver. Hay gráficas que no
# repintan la consola de texto cuando cage suelta la pantalla y se quedan
# en negro: pasar por otra consola obliga a repintarla.
chvt 2 2>/dev/null
chvt 1 2>/dev/null
if [ -w /dev/tty1 ]; then
    case "${SERVICE_RESULT:-success}" in
        success) what="Interfaz cerrada." ;;
        *) what="La interfaz se ha cerrado por un error (journalctl -u partshield-gui)." ;;
    esac
    printf '\n\n  %s Para volver a abrirla, escribe:  partshield-gui\n\n' "$what" > /dev/tty1
fi
exit 0
