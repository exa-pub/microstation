#!/bin/sh
# Section budget and application image size of the built firmware (`./build.sh`).
#
#   ./size.sh                # the Core2's (ESP32: IRAM, DRAM and the main stack, flash code)
#   ./size.sh epaper-1in54-v2   # the Waveshare board's (ESP32-S3: sections and the image)
#   ELF=path ./size.sh       # another build of the same board
set -e
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
. "$HOME/export-esp.sh"
if [ "$1" = epaper-1in54-v2 ]; then
    ELF=${ELF:-${CARGO_TARGET_DIR:-target/epaper-1in54-v2}/xtensa-esp32s3-none-elf/release/station-fw}
    # (the S3's budget is not tuned yet: its sections as they are)
    xtensa-esp32s3-elf-size -A "$ELF" | awk '$2 > 0 && $1 ~ /^\./ && $1 !~ /^\.(debug|comment|xtensa)/ { printf "%-20s %9d\n", $1, $2 }'
    espflash save-image --chip esp32s3 --flash-size 8mb "$ELF" target/epaper-1in54-v2.app.bin >/dev/null
    size=$(stat -c %s target/epaper-1in54-v2.app.bin)
    printf "application image: %d bytes = %d %% of the OTA slot (3801088, partitions-8mb.csv)\n" "$size" "$((100 * size / 3801088))"
    exit 0
fi
ELF=${ELF:-target/xtensa-esp32-none-elf/release/station-fw}
xtensa-esp32-elf-size -A "$ELF" | awk '
  /^\.(rwtext|rwtext\.hot|rwtext\.wifi|vectors|data|data\.wifi|bss|noinit|rodata|rodata\.wifi|eh_frame_hdr|flash\.appdesc|text|stack|dram2_uninit) / { s[$1]=$2 }
  END {
    iram = s[".rwtext"] + s[".rwtext.hot"] + s[".rwtext.wifi"] + s[".vectors"]; iram_len = 128*1024 - 1024
    dram = s[".data"] + s[".data.wifi"] + s[".bss"] + s[".noinit"]
    printf "IRAM  (130048 B): %d used, %d free\n", iram, iram_len - iram
    printf "DRAM  (196608 B): .data %d + .bss %d (incl. %d B static heap) = %d; main stack = the rest = %d\n", s[".data"] + s[".data.wifi"], s[".bss"], 39*1024, dram, s[".stack"]
    printf "DRAM2 ( 98768 B): heap region (reclaimed bootloader RAM)\n"
    # the linker script of esp-hal gives the code 0x400D0020..0x403D0000; the chip can map up to 0x40400000
    irom = 3145696
    printf "flash code  : %d of %d (%.1f %%, %d free; the chip maps 3342336)\n", s[".text"], irom, 100 * s[".text"] / irom, irom - s[".text"]
    printf "flash rodata: %d\n", s[".rodata"] + s[".rodata.wifi"] + s[".flash.appdesc"] + s[".eh_frame_hdr"]
  }'
espflash save-image --chip esp32 --flash-size 16mb "$ELF" target/core2-v13.app.bin >/dev/null
size=$(stat -c %s target/core2-v13.app.bin)
printf "application image: %d bytes = %d %% of the OTA slot (4194304)\n" "$size" "$((100 * size / 4194304))"
