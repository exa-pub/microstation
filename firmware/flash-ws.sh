#!/bin/sh
# Flash the Waveshare firmware (./build.sh epaper-1in54-v2) to one board, by its by-id path:
#   ./flash-ws.sh NAME|MAC [ELF]
# NAME picks WS_MAC_NAME from the environment or ../tools/hw/boards.env (see boards.env.example).
# The partition table is the one the last build used (target/epaper-1in54-v2.bin.table:
# partitions-8mb.csv, or partitions-8mb-dev.csv for a bring-up image); TABLE=... overrides.
# Retries while a running firmware keeps resetting (the USB-Serial-JTAG port comes and goes).
# Writes bootloader, partition table and app, and erases otadata; nvs, kv and storage stay.
set -e
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
case "$1" in
    *:*:*:*:*:*) MAC=$1 ;;
    *[!A-Za-z0-9_]*|"") echo "usage: $0 NAME|MAC [ELF]" >&2; exit 2 ;;
    *)
        eval "MAC=\${WS_MAC_$1:-}"
        if [ -z "$MAC" ] && [ -f ../tools/hw/boards.env ]; then
            MAC=$(sed -n "s/^WS_MAC_$1=[\"']*\([^\"']*\).*/\1/p" ../tools/hw/boards.env | tail -1)
        fi
        [ -n "$MAC" ] || { echo "no WS_MAC_$1: see tools/hw/boards.env.example" >&2; exit 2; } ;;
esac
PORT=/dev/serial/by-id/usb-Espressif_USB_JTAG_serial_debug_unit_$MAC-if00
ELF=${2:-target/epaper-1in54-v2/xtensa-esp32s3-none-elf/release/station-fw}
TABLE=${TABLE:-$(cat target/epaper-1in54-v2.bin.table 2>/dev/null || echo partitions-8mb.csv)}
for i in 1 2 3 4 5 6 7 8 9 10; do
    while [ ! -e "$PORT" ]; do sleep 0.05; done
    if espflash flash -p "$PORT" --non-interactive --chip esp32s3 --flash-size 8mb \
        --flash-mode dio --flash-freq 80mhz --partition-table "$TABLE" \
        --erase-parts otadata "$ELF"; then
        exit 0
    fi
    sleep 0.3
done
exit 1
