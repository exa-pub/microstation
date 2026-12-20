#!/bin/sh
# Build the firmware of one board and its merged flash image (bootloader + partition table +
# application), which the emulator and esptool/espflash accept. A board is named by its id
# (`BoardCaps.id`): core2-v13 (the default) or epaper-1in54-v2.
#
#   ./build.sh                      # M5Stack Core2 v1.3 -> target/core2-v13.bin (16 MB)
#   ./build.sh core2-v13 --features …   # the same, with extra cargo arguments
#   ./build.sh epaper-1in54-v2      # Waveshare ESP32-S3-ePaper-1.54 V2 -> target/epaper-1in54-v2.bin (8 MB)
#   ./build.sh p4-function-ev-v16   # ESP32-P4X-Function-EV-Board: the bring-up image (src/bare/)
#   ./build.sh epaper-1in54-v2 --features bringup   # the same with the bench console, on the
#                                   # development table (partitions-8mb-dev.csv: one 7 MB slot)
#   STATION_TIME_HOST=172.17.0.1 STATION_TIME_PORT=18180 ./build.sh    # test build (see README.md)
#   OUT=/path/image.bin ./build.sh  # another output file (and /path/image.app.bin)
#   PADDING=no ./build.sh           # the merged image without the empty rest of the flash
#                                   # (what a release ships: firmware/release.sh)
# Also written: the application image alone, as it sits in an OTA slot, for `fwpack pack`
# (the output's name with .app.bin: target/core2-v13.app.bin); the board's chip, flash size and
# partition table come with its id, so nobody types the combination. The Core2 builds in cargo's
# default target directory, the Waveshare board in target/epaper-1in54-v2. Paths of this
# machine are not compiled in: the repository is `.`, the home directory `~` (panic messages,
# debug information).
set -e
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
. "$HOME/export-esp.sh"
ROOT=$(cd .. && pwd)
# (added to the rustflags of .cargo/config.toml; the later prefix wins where both match)
REMAP="build.rustflags=[\"--remap-path-prefix=$HOME=~\", \"--remap-path-prefix=$ROOT=.\"]"
PAD=
[ "${PADDING:-yes}" = no ] && PAD=--skip-padding
BOARD=core2-v13
case "$1" in
    core2-v13|epaper-1in54-v2|p4-function-ev-v16) BOARD=$1; shift ;;
    -*|"") ;;
    *) echo "build.sh: board core2-v13, epaper-1in54-v2 or p4-function-ev-v16" >&2; exit 2 ;;
esac
OUT=${OUT:-target/$BOARD.bin}
# the application image alone, as it sits in an OTA slot: what `fwpack pack` makes an update
# package of
APP=${APP:-${OUT%.bin}.app.bin}
case $BOARD in
core2-v13)
    cargo build --release --config "$REMAP" "$@"
    ELF=${CARGO_TARGET_DIR:-target}/xtensa-esp32-none-elf/release/station-fw
    espflash save-image --chip esp32 --merge $PAD --flash-size 16mb --flash-mode dio --flash-freq 40mhz \
        --partition-table partitions.csv "$ELF" "$OUT" >/dev/null
    espflash save-image --chip esp32 --flash-size 16mb --flash-mode dio --flash-freq 40mhz \
        "$ELF" "$APP" >/dev/null
    ls -l "$OUT" "$APP"
    ;;
epaper-1in54-v2)
    # (its own target directory, apart from the Core2 build's)
    export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target/$BOARD}
    cargo build --release --config "$REMAP" --no-default-features --features board-$BOARD \
        --target xtensa-esp32s3-none-elf "$@"
    ELF=$CARGO_TARGET_DIR/xtensa-esp32s3-none-elf/release/station-fw
    # DIO at 80 MHz in the image header; the second-stage bootloader switches to QIO itself.
    # esp-hal's PSRAM set-up assumes 80 MHz flash (`PsramConfig::flash_frequency`).
    # (a bring-up image does not fit a slot of the production table)
    case "$*" in
        *bringup*) TABLE=partitions-8mb-dev.csv ;;
        *) TABLE=partitions-8mb.csv ;;
    esac
    espflash save-image --chip esp32s3 --merge $PAD --flash-size 8mb --flash-mode dio --flash-freq 80mhz \
        --partition-table $TABLE "$ELF" "$OUT" >/dev/null
    echo "$TABLE" > "$OUT.table"
    espflash save-image --chip esp32s3 --flash-size 8mb --flash-mode dio --flash-freq 80mhz \
        "$ELF" "$APP" >/dev/null
    ls -l "$OUT" "$APP"
    ;;
p4-function-ev-v16)
    # (RISC-V, linked by rust-lld: the target's own rustflags in .cargo/config.toml, so the
    # path remapping goes there; P4 silicon v3.x, which espflash's bootloader expects)
    export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target/$BOARD}
    T=riscv32imafc-unknown-none-elf
    cargo build --release --no-default-features --features board-$BOARD --target $T \
        --config "target.$T.rustflags=[\"--remap-path-prefix=$HOME=~\", \"--remap-path-prefix=$ROOT=.\"]" "$@"
    ELF=$CARGO_TARGET_DIR/$T/release/station-bare
    espflash save-image --chip esp32p4 --merge $PAD --flash-size 16mb --flash-mode dio --flash-freq 40mhz \
        --partition-table partitions.csv "$ELF" "$OUT" >/dev/null
    espflash save-image --chip esp32p4 --flash-size 16mb --flash-mode dio --flash-freq 40mhz \
        "$ELF" "$APP" >/dev/null
    ls -l "$OUT" "$APP"
    ;;
esac
