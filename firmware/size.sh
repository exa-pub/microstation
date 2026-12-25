#!/bin/sh
# Section budget of an image built by ./build.sh (which prints the room in the OTA slot).
#
#   ./size.sh                  # the ESP32's, esp32-touch-rect: IRAM, DRAM and the main stack, flash code
#   ./size.sh s3-epaper        # another's sections
#   ELF=path ./size.sh IMAGE   # another build of the same image
set -e
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
. "$HOME/export-esp.sh"
IMAGE=${1:-esp32-touch-rect}
grep -qx -- "$IMAGE" images.txt || { echo "size.sh: no image $IMAGE (images.txt)" >&2; exit 2; }
case $IMAGE in
    s3-*) SIZE=xtensa-esp32s3-elf-size TARGET=xtensa-esp32s3-none-elf ;;
    p4*) SIZE=riscv32-esp-elf-size TARGET=riscv32imafc-unknown-none-elf ;;
    *) SIZE=xtensa-esp32-elf-size TARGET=xtensa-esp32-none-elf ;;
esac
ELF=${ELF:-${CARGO_TARGET_DIR:-target/$IMAGE}/$TARGET/release/station-fw}
if [ "$TARGET" != xtensa-esp32-none-elf ]; then
    # (the S3's and the P4's budgets are not tuned yet: their sections as they are)
    $SIZE -A "$ELF" | awk '$2 > 0 && $1 ~ /^\./ && $1 !~ /^\.(debug|comment|xtensa)/ { printf "%-20s %9d\n", $1, $2 }'
    exit
fi
$SIZE -A "$ELF" | awk '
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
