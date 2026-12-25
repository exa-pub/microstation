#!/bin/sh
# Every image still builds: `cargo check` of each (images.txt), in its production configuration and
# with the bring-up console. The guard that work for one board or chip does not break another
# (CONTRIBUTING.md).
#
#   ./check.sh                 # all of them
#   ./check.sh s3-round p4     # some of them
#
# One target directory per chip (target/check-<chip>). Nothing is linked: that an image fits (code
# region, slot) and keeps its main stack is what build.sh checks, for every image in the CI.
set -e
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
. "$HOME/export-esp.sh"
for image in ${*:-$(cat images.txt)}; do
    # (its name begins with its chip's, tools/boarddesc/src/image.rs)
    case $image in s3-*) soc=esp32s3 ;; p4*) soc=esp32p4 ;; *) soc=esp32 ;; esac
    target=xtensa-$soc-none-elf
    [ "$soc" = esp32p4 ] && target=riscv32imafc-unknown-none-elf
    for extra in "" ",bringup"; do
        echo "== check: $image${extra:+, bring-up}"
        STATION_IMAGE=$image CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target/check-$soc} cargo check --release \
            --no-default-features --features "image-$soc$extra" --target "$target"
    done
done
echo "== check: every image builds"
