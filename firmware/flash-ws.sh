#!/bin/sh
# Build the Waveshare e-paper's firmware and flash it to one board of the bench, by its by-id path:
#   ./flash-ws.sh NAME|MAC [cargo arguments]
# NAME picks WS_MAC_NAME from the environment or ../tools/hw/boards.env (see boards.env.example).
# What is written, and what stays: ./flash.sh.
set -e
cd "$(dirname "$0")"
case "$1" in
    *:*:*:*:*:*) MAC=$1 ;;
    *[!A-Za-z0-9_]*|"") echo "usage: $0 NAME|MAC [cargo arguments]" >&2; exit 2 ;;
    *)
        eval "MAC=\${WS_MAC_$1:-}"
        if [ -z "$MAC" ] && [ -f ../tools/hw/boards.env ]; then
            MAC=$(sed -n "s/^WS_MAC_$1=[\"']*\([^\"']*\).*/\1/p" ../tools/hw/boards.env | tail -1)
        fi
        [ -n "$MAC" ] || { echo "no WS_MAC_$1: see tools/hw/boards.env.example" >&2; exit 2; } ;;
esac
shift
exec ./flash.sh epaper-1in54-v2 "/dev/serial/by-id/usb-Espressif_USB_JTAG_serial_debug_unit_$MAC-if00" "$@"
