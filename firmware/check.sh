#!/bin/sh
# Every board still builds: `cargo check` of every configuration that ships or is flashed for
# bring-up. The guard that work for one board or chip does not break another
# (CONTRIBUTING.md).
#
#   ./check.sh              # every board under boards/, every shared image (images.txt)
#   ./check.sh core2-v11    # some of them
#
# Each board in its production configuration and with the bring-up console; the Core2 v1.3 in
# cargo's default target directory, the others in one directory per chip
# (target/check-<chip>), as their checks share every crate but the firmware. Nothing is linked:
# that the images fit (code region, slot) is the CI's check (.github/workflows/boards.yml).
set -e
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
. "$HOME/export-esp.sh"
BOARDS=${*:-$(ls ../boards) $(cat images.txt)}
for id in $BOARDS; do
    if [ -f "../boards/$id/board.toml" ]; then
        soc=$(sed -n 's/^soc *= *"\(.*\)".*/\1/p' "../boards/$id/board.toml")
        feature=board-$id
    else
        # (a shared image: its name begins with its chip's, tools/boarddesc/src/image.rs)
        case $id in s3-*) soc=esp32s3 ;; p4-*) soc=esp32p4 ;; *) soc=esp32 ;; esac
        feature=image-$soc
    fi
    target=xtensa-$soc-none-elf
    bringup=",bringup"
    [ "$soc" = esp32p4 ] && target=riscv32imafc-unknown-none-elf
    for extra in "" "$bringup"; do
        echo "== check: $id${extra:+, bring-up}"
        if [ "$id" = core2-v13 ]; then
            cargo check --release ${extra:+--features bringup}
        else
            STATION_IMAGE=$id CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target/check-$soc} cargo check --release \
                --no-default-features --features "$feature$extra" --target "$target"
        fi
    done
done
if [ $# -eq 0 ]; then
    # every UI profile, also those no board of the tree picks yet: on the BOX-3's hardware
    for ui in compact round; do
        echo "== check: the $ui profile (esp32-s3-box-3)"
        STATION_UI=$ui CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target/check-esp32s3} cargo check \
            --release --no-default-features --features board-esp32-s3-box-3 \
            --target xtensa-esp32s3-none-elf
    done
fi
echo "== check: every board builds"
