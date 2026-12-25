#!/bin/sh
# Build a board's image and put it on the board; the saved networks, the sign-in and the files stay.
#
#   ./flash.sh BOARD [PORT] [cargo arguments]
#
#   ./flash.sh core2-v13                    # (espflash finds the port, or asks)
#   ./flash.sh sticks3 /dev/ttyACM0
#   ./flash.sh sticks3 /dev/ttyACM0 --features bringup
#
# Writes the board's id, the bootloader, the partition table and the application (ota_0), and erases
# otadata (docs/development.md); nothing of kv, nvs and storage. A running firmware may keep
# resetting a chip's own USB port, which then comes and goes: ten tries.
set -e
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
case "$1" in -*|"") sed -n '2,8p' "$0" >&2; exit 2 ;; esac
BOARD=$1; shift
[ -f "../boards/$BOARD/board.toml" ] || { echo "flash.sh: no board $BOARD (boards/)" >&2; exit 2; }
PORT=
case "$1" in -*|"") ;; *) PORT=$1; shift ;; esac
./build.sh "$BOARD" "$@"
# the image and its chip, then the flash size and the partition table
read -r IMAGE SOC _ MB TABLE <<EOF
$(cd ../tools/boarddesc && CARGO_TARGET_DIR=../../.target/boarddesc cargo run -q --example image -- "$BOARD" build | tr '\n' ' ')
EOF
case "$*" in *bringup*) [ ! -f "${TABLE%.csv}-dev.csv" ] || TABLE=${TABLE%.csv}-dev.csv ;; esac
case $SOC in
    esp32p4) TARGET=riscv32imafc-unknown-none-elf ;;
    *) TARGET=xtensa-$SOC-none-elf ;;
esac
ELF=${CARGO_TARGET_DIR:-target/$IMAGE}/$TARGET/release/station-fw
FREQ=40mhz
[ "$SOC" = esp32s3 ] && FREQ=80mhz
ID=target/$BOARD.id.bin
python3 ../tools/boarddesc/board_id.py "$BOARD" -o "$ID"
write() {
    COMMAND=$1; shift
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        while [ -n "$PORT" ] && [ ! -e "$PORT" ]; do sleep 0.05; done
        if espflash "$COMMAND" ${PORT:+-p "$PORT" --non-interactive} --chip "$SOC" "$@"; then return 0; fi
        sleep 0.3
    done
    return 1
}
write write-bin 0x12000 "$ID"
write flash --flash-size "${MB}mb" --flash-mode dio --flash-freq $FREQ --partition-table "$TABLE" \
    --erase-parts otadata "$ELF"
