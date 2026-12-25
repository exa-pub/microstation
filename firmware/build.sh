#!/bin/sh
# Build the firmware of one board and its merged flash image (bootloader + partition table +
# application), which the emulator and esptool/espflash accept. A board is named by its id
# (`BoardCaps.id`, the directory under boards/): core2-v13 (the default), epaper-1in54-v2, ...
#
#   ./build.sh                      # M5Stack Core2 v1.3 -> target/core2-v13.bin (16 MB)
#   ./build.sh core2-v13 --features …   # the same, with extra cargo arguments
#   ./build.sh epaper-1in54-v2      # Waveshare ESP32-S3-ePaper-1.54 V2 -> target/epaper-1in54-v2.bin (8 MB)
#   ./build.sh p4-func-ev-v16       # ESP32-P4X-Function-EV-Board (RISC-V)
#   ./build.sh epaper-1in54-v2 --features bringup   # the same with the bench console, on the
#                                   # development table (partitions-8mb-dev.csv: one 7 MB slot)
#   STATION_TIME_HOST=172.17.0.1 STATION_TIME_PORT=18180 ./build.sh    # test build (see README.md)
#   OUT=/path/image.bin ./build.sh  # another output file (and /path/image.app.bin)
#   ./build.sh s3-compact           # a shared image: all ESP32-S3 boards of the compact UI
#                                   # (docs/decisions/shared-images.md) -> target/s3-compact-8mb.bin, -16mb.bin,
#                                   # without a board id (tools/boarddesc/board_id.py writes it)
#   PADDING=no ./build.sh           # the merged image without the empty rest of the flash
#                                   # (what a release ships: firmware/release.sh)
# Also written: the application image alone, as it sits in an OTA slot, for `fwpack pack`
# (the output's name with .app.bin: target/core2-v13.app.bin); the board's chip, flash size and
# partition table come from its descriptor, so nobody types the combination. The Core2 v1.3
# builds in cargo's default target directory, every other board in target/<id>. Paths of this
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
    -*|"") ;;
    *) BOARD=$1; shift ;;
esac
DESC=../boards/$BOARD/board.toml
SHARED=
if [ -f "$DESC" ]; then
    # the chip and the flash size from the descriptor's [chip]
    SOC=$(sed -n 's/^soc *= *"\(.*\)".*/\1/p' "$DESC")
    FLASH_MB=$(sed -n 's/^flash_mb *= *\([0-9]*\).*/\1/p' "$DESC")
else
    # a shared image, `<chip>-<ui>` (tools/boarddesc/src/image.rs): its chip, its boards' flash sizes
    SHARED=1
    FOR=$(cd ../tools/boarddesc && CARGO_TARGET_DIR=$ROOT/.target/boarddesc cargo run -q --example image -- "$BOARD" build) ||
        { echo "build.sh: no board $BOARD (boards/<id>/board.toml), no image of that name" >&2; exit 2; }
    SOC=${FOR%% *} FLASH_MB=${FOR#* }
    export STATION_IMAGE=$BOARD
fi
case $SOC in
    # DIO at 80 MHz in the S3's image header; the second-stage bootloader switches to QIO
    # itself. esp-hal's PSRAM set-up assumes 80 MHz flash (`PsramConfig::flash_frequency`).
    esp32) FREQ=40mhz ;;
    esp32s3) FREQ=80mhz ;;
    esp32p4) FREQ=40mhz ;;
    *) echo "build.sh: $BOARD: chip $SOC" >&2; exit 2 ;;
esac
# The P4 is RISC-V, linked by rust-lld with the target's own rustflags in .cargo/config.toml,
# so the path remapping goes there.
BIN=station-fw
case $SOC in
    esp32p4) TARGET=riscv32imafc-unknown-none-elf
        REMAP=$(echo "$REMAP" | sed "s/^build\./target.$TARGET./") ;;
    *) TARGET=xtensa-$SOC-none-elf ;;
esac
# (a bring-up image does not fit a slot of the 8 MB production table, a shared one's none of the
# 16 MB table's either; the P4's slots are larger)
table() {
    case $SOC/$1 in
        esp32p4/16|esp32p4/32) echo partitions-p4.csv ;;
        */16|*/32) case "$SHARED/$2" in 1/*bringup*) echo partitions-dev.csv ;; *) echo partitions.csv ;; esac ;;
        # (the shared images' slots are larger; s3-epaper's are the released e-paper's)
        */8) V2=-v2
            { [ -z "$SHARED" ] || [ "$BOARD" = s3-epaper ]; } && V2=
            case "$2" in *bringup*) echo partitions-8mb$V2-dev.csv ;; *) echo partitions-8mb$V2.csv ;; esac ;;
        *) echo "build.sh: $BOARD: $1 MB of flash" >&2; exit 2 ;;
    esac
}
ARGS=$*
OUT=${OUT:-target/$BOARD.bin}
# the application image alone, as it sits in an OTA slot: what `fwpack pack` makes an update
# package of
APP=${APP:-${OUT%.bin}.app.bin}
if [ "$BOARD" = core2-v13 ]; then
    cargo build --release --config "$REMAP" "$@"
else
    # (its own target directory, apart from the Core2 v1.3's)
    export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target/$BOARD}
    FEATURE=board-$BOARD
    [ -z "$SHARED" ] || FEATURE=image-$SOC
    cargo build --release --config "$REMAP" --no-default-features --features $FEATURE \
        --target $TARGET "$@"
fi
ELF=${CARGO_TARGET_DIR:-target}/$TARGET/release/$BIN
# The main stack is what the statics leave of the internal RAM; a call takes 27.5 KB of it. An
# image with less would overflow at its first call, on the board.
if [ "$SOC" != esp32p4 ]; then
    STACK=$(xtensa-$SOC-elf-size -A "$ELF" | awk '$1 == ".stack" { print $2 }')
    if [ "${STACK:-0}" -lt 30000 ]; then
        echo "build.sh: $BOARD: main stack ${STACK:-unknown} bytes, less than 30000" >&2
        exit 1
    fi
fi
# (the flash size in an application image's header is not read: the bootloader has its own)
espflash save-image --chip "$SOC" --flash-size "${FLASH_MB##* }mb" --flash-mode dio --flash-freq $FREQ \
    "$ELF" "$APP" >/dev/null
# A shared image must leave its boards' smallest slot room to grow: 32 KiB.
if [ -n "$SHARED" ]; then
    case "$ARGS" in *bringup*) ;; *)
        SIZE=$(wc -c < "$APP") FREE=
        for MB in $FLASH_MB; do
            SLOT=$(awk -F, '$1 ~ /^ota_1/ { gsub(/ /, "", $5); print $5 }' "$(table "$MB" "$ARGS")")
            [ -n "$FREE" ] && [ $FREE -le $((SLOT - SIZE)) ] || FREE=$((SLOT - SIZE))
        done
        echo "$BOARD: $SIZE bytes, $((FREE / 1024)) KiB free in the smallest slot"
        if [ $FREE -lt 32768 ]; then
            echo "build.sh: $BOARD: $FREE bytes free in the smallest slot, less than 32768" >&2
            exit 1
        fi ;;
    esac
fi
for MB in $FLASH_MB; do
    TABLE=$(table "$MB" "$ARGS")
    FILE=$OUT
    [ -z "$SHARED" ] || FILE=${OUT%.bin}-${MB}mb.bin
    espflash save-image --chip "$SOC" --merge $PAD --flash-size ${MB}mb --flash-mode dio --flash-freq $FREQ \
        --partition-table $TABLE "$ELF" "$FILE" >/dev/null
    [ "$MB" = 8 ] && echo "$TABLE" > "$FILE.table"
    ls -l "$FILE"
done
ls -l "$APP"
