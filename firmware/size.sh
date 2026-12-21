#!/bin/sh
# Section budget and application image size of a board's built firmware (`./build.sh BOARD`).
#
#   ./size.sh                  # the Core2 v1.3's (ESP32: IRAM, DRAM and the main stack, flash code)
#   ./size.sh epaper-1in54-v2  # another board's (an ESP32's as above; an ESP32-S3's sections)
#   ELF=path ./size.sh BOARD   # another build of the same board
set -e
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
. "$HOME/export-esp.sh"
BOARD=${1:-core2-v13}
DESC=../boards/$BOARD/board.toml
[ -f "$DESC" ] || { echo "size.sh: no board $BOARD" >&2; exit 2; }
SOC=$(sed -n 's/^soc *= *"\(.*\)".*/\1/p' "$DESC")
FLASH_MB=$(sed -n 's/^flash_mb *= *\([0-9]*\).*/\1/p' "$DESC")
if [ "$BOARD" = core2-v13 ]; then DIR=${CARGO_TARGET_DIR:-target}; else DIR=${CARGO_TARGET_DIR:-target/$BOARD}; fi
case $SOC in esp32p4) TRIPLE=riscv32imafc-unknown-none-elf ;; *) TRIPLE=xtensa-$SOC-none-elf ;; esac
ELF=${ELF:-$DIR/$TRIPLE/release/station-fw}
case $SOC/$FLASH_MB in esp32p4/*) TABLE=partitions-p4.csv ;; */8) TABLE=partitions-8mb.csv ;; *) TABLE=partitions.csv ;; esac
SLOT=$(awk -F, '$1 ~ /^ota_1/ { gsub(/ /, "", $5); print $5 }' "$TABLE")
if [ "$SOC" != esp32 ]; then
    # (the S3's and the P4's budgets are not tuned yet: their sections as they are)
    case $SOC in esp32p4) SIZE=riscv32-esp-elf-size ;; *) SIZE=xtensa-$SOC-elf-size ;; esac
    $SIZE -A "$ELF" | awk '$2 > 0 && $1 ~ /^\./ && $1 !~ /^\.(debug|comment|xtensa)/ { printf "%-20s %9d\n", $1, $2 }'
else
xtensa-esp32-elf-size -A "$ELF" | awk '
  /^\.(rwtext|rwtext\.hot|rwtext\.wifi|vectors|data|data\.wifi|bss|noinit|rodata|rodata\.wifi|eh_frame_hdr|flash\.appdesc|text|stack|dram2_uninit) / { s[$1]=$2 }
  END {
    iram = s[".rwtext"] + s[".rwtext.hot"] + s[".rwtext.wifi"] + s[".vectors"]; iram_len = 128*1024 - 1024
    dram = s[".data"] + s[".data.wifi"] + s[".bss"] + s[".noinit"]
    printf "IRAM  (130048 B): %d used, %d free\n", iram, iram_len - iram
    printf "DRAM  (196608 B): .data %d + .bss %d (incl. %d B static heap) = %d; main stack = the rest = %d\n", s[".data"] + s[".data.wifi"], s[".bss"], 39*1024, dram, s[".stack"]
    printf "DRAM2 ( 98768 B): heap region (reclaimed bootloader RAM)\n"
    # irom_seg: 0x400D0020..0x40400000, what the flash MMU maps for instructions
    irom = 3342304
    printf "flash code  : %d of %d (%.1f %%, %d free)\n", s[".text"], irom, 100 * s[".text"] / irom, irom - s[".text"]
    printf "flash rodata: %d\n", s[".rodata"] + s[".rodata.wifi"] + s[".flash.appdesc"] + s[".eh_frame_hdr"]
  }'
fi
espflash save-image --chip "$SOC" --flash-size "${FLASH_MB}mb" "$ELF" "target/$BOARD.size.bin" >/dev/null
size=$(stat -c %s "target/$BOARD.size.bin")
rm -f "target/$BOARD.size.bin"
printf "application image: %d bytes = %d %% of the OTA slot (%d, %s)\n" "$size" "$((100 * size / SLOT))" "$((SLOT))" "$TABLE"
