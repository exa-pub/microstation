#!/bin/sh
# Build a firmware image, the one that all boards of a chip and a UI share (images.txt,
# docs/decisions/shared-images.md), and the merged flash image (bootloader, partition table,
# application) that the emulator and esptool/espflash write at 0x0.
#
#   ./build.sh sticks3              # a board: its image, s3-compact, as target/sticks3.bin for this
#                                   # board (its flash size, partition table and id)
#   ./build.sh                      # the same for the M5Stack Core2 v1.3 (core2-v13)
#   ./build.sh s3-compact           # an image: target/s3-compact-8mb.bin, -16mb.bin, without a
#                                   # board's id (tools/boarddesc/board_id.py writes it)
#   ./build.sh sticks3 --features bringup   # extra cargo arguments: here the bench console, on the
#                                   # development table (partitions-*-dev.csv: one large slot)
#   STATION_TIME_HOST=172.17.0.1 STATION_TIME_PORT=18180 ./build.sh    # test build (build.rs)
#   OUT=/path/image.bin ./build.sh  # another output file (and /path/image.app.bin)
#   PADDING=no ./build.sh           # the merged image without the empty rest of the flash
#                                   # (what a release ships: release.sh)
#
# To put it on a board: ./flash.sh. Also written: the application alone, as it sits in an OTA slot
# (the output's name with .app.bin), for `fwpack pack`. Each image builds in target/<image>. Paths of
# this machine are not compiled in: the repository is `.`, the home directory `~` (panic messages,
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
NAME=core2-v13
case "$1" in
    -*|"") ;;
    *) NAME=$1; shift ;;
esac
# the image, its chip, the board (`-`: an image was named); then flash size and partition table
FOR=$(cd ../tools/boarddesc && CARGO_TARGET_DIR=$ROOT/.target/boarddesc cargo run -q --example image -- "$NAME" build) ||
    { echo "build.sh: no board (boards/) and no image (images.txt) $NAME" >&2; exit 2; }
read -r IMAGE SOC BOARD <<EOF
$FOR
EOF
TABLES=$(echo "$FOR" | tail -n +2)
export STATION_IMAGE=$IMAGE
BIN=station-fw
# DIO at 80 MHz in the S3's image header; the second-stage bootloader switches to QIO itself.
# esp-hal's PSRAM set-up assumes 80 MHz flash (`PsramConfig::flash_frequency`).
FREQ=40mhz
[ "$SOC" = esp32s3 ] && FREQ=80mhz
# The P4 is RISC-V, linked by rust-lld with the target's own rustflags in .cargo/config.toml,
# so the path remapping goes there.
case $SOC in
    esp32p4) TARGET=riscv32imafc-unknown-none-elf
        REMAP=$(echo "$REMAP" | sed "s/^build\./target.$TARGET./") ;;
    *) TARGET=xtensa-$SOC-none-elf ;;
esac
ARGS=$*
# the application image alone, as it sits in an OTA slot: what `fwpack pack` makes an update
# package of
OUT=${OUT:-target/$NAME.bin}
APP=${APP:-${OUT%.bin}.app.bin}
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target/$IMAGE}
cargo build --release --config "$REMAP" --no-default-features --features "image-$SOC" --target $TARGET "$@"
ELF=$CARGO_TARGET_DIR/$TARGET/release/$BIN
# The main stack is what the statics leave of the internal RAM; a call takes 27.9 KB of it. An
# image with less would overflow at its first call, on the board.
if [ "$SOC" != esp32p4 ]; then
    STACK=$(xtensa-$SOC-elf-size -A "$ELF" | awk '$1 == ".stack" { print $2 }')
    if [ "${STACK:-0}" -lt 30000 ]; then
        echo "build.sh: $IMAGE: main stack ${STACK:-unknown} bytes, less than 30000" >&2
        exit 1
    fi
fi
# (the flash size in an application image's header is not read: the bootloader has its own)
espflash save-image --chip "$SOC" --flash-size 16mb --flash-mode dio --flash-freq $FREQ "$ELF" "$APP" >/dev/null
SIZE=$(wc -c < "$APP")
while read -r MB TABLE; do
    # (a bring-up image fits no slot but the P4's)
    DEV=${TABLE%.csv}-dev.csv
    case "$ARGS" in *bringup*) [ ! -f "$DEV" ] || TABLE=$DEV ;; esac
    FILE=$OUT
    [ "$BOARD" != - ] || FILE=${OUT%.bin}-${MB}mb.bin
    espflash save-image --chip "$SOC" --merge $PAD --flash-size "${MB}mb" --flash-mode dio --flash-freq $FREQ \
        --partition-table "$TABLE" "$ELF" "$FILE" >/dev/null
    # what an update over the air leaves room for: 32 KiB to grow
    SLOT=$(awk -F, '$1 ~ /^ota_1/ { gsub(/ /, "", $5); print $5 }' "$TABLE")
    if [ -n "$SLOT" ]; then
        FREE=$((SLOT - SIZE))
        echo "$IMAGE, $MB MB flash: $SIZE bytes, $((FREE / 1024)) KiB free in the slot"
        if [ $FREE -lt 32768 ]; then
            echo "build.sh: $IMAGE: $FREE bytes free in the slot of $TABLE, less than 32768" >&2
            exit 1
        fi
    fi
    ls -l "$FILE"
done <<EOF
$TABLES
EOF
# (as in the field: the stations released before there were ids have none)
WITHOUT_ID=$(cd ../tools/boarddesc && CARGO_TARGET_DIR=$ROOT/.target/boarddesc cargo run -q --example image -- "$IMAGE" without-id)
case "$BOARD" in
    -|"$WITHOUT_ID") ;;
    *) python3 ../tools/boarddesc/board_id.py "$BOARD" "$OUT" ;;
esac
ls -l "$APP"
