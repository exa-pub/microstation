#!/bin/sh
# Every board still builds: `cargo check` of every configuration that ships or is flashed for
# bring-up. The guard that work for one chip does not break the other
# (CONTRIBUTING.md).
#
#   ./check.sh
#
# Each board in its production configuration and with the bring-up console; the Waveshare board
# (ESP32-S3) as `./build.sh epaper-1in54-v2` builds it (its target directory too).
set -e
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
. "$HOME/export-esp.sh"
echo "== check: core2-v13"
cargo check --release
echo "== check: core2-v13, bring-up"
cargo check --release --features bringup
echo "== check: epaper-1in54-v2"
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target/epaper-1in54-v2} cargo check --release --no-default-features \
    --features board-epaper-1in54-v2 --target xtensa-esp32s3-none-elf
echo "== check: epaper-1in54-v2, bring-up"
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target/epaper-1in54-v2} cargo check --release --no-default-features \
    --features board-epaper-1in54-v2,bringup --target xtensa-esp32s3-none-elf
echo "== check: p4-function-ev-v16 (bring-up image)"
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target/p4-function-ev-v16} cargo check --release --no-default-features \
    --features board-p4-function-ev-v16 --target riscv32imafc-unknown-none-elf
echo "== check: every board builds"
