#!/bin/sh
# The release files of one image (images.txt); tools/ci/publish.py puts those of all of them into a
# release (docs/decisions/release-channels.md):
#
#   ./release.sh IMAGE VERSION OUTDIR
#
#   VERSION   0.3.1 (a release), 0.3.1-rc.2 (a candidate) or 0.3.1-g1a2b3c4 (a pull request: a
#             development build); a leading v is dropped
#   OUTDIR    receives, with V the version:
#     IMAGE-V.gbfw         the update package (tools/fwpack), which lists the image's boards; the
#                          installer takes the application from it
#     IMAGE-V.manifest.json  the image's part of the release's manifest.json, in which every station
#                          looks for its board: the package by this release's own URL, valid when a
#                          newer one is out, and the boards (docs/decisions/firmware-updates.md)
#     IMAGE-V-boot-Nmb.bin for the installer: the bootloader and the partition table for N MB of
#                          flash, written at 0x0 (0x9000 bytes)
#     IMAGE-V.elf          the symbols, for crash backtraces: function names (line numbers would be
#                          13 MB; the code depends on the debug setting, so it is one for all)
#   and for a board whose stations have no id on the flash (docs/decisions/shared-images.md):
#     BOARD-V.gbfw, manifest-BOARD.json   the same image under the board's name: stations before
#                                         v0.6.0 ask for it and take no other
#     BOARD-V-full.bin     a merged image for an installation by hand, written at 0x0
#
# The build is the production one: the default update address (platform/update.rs), nothing from the
# build machine's environment that tests use. TEST_RELEASES=URL: a test release instead, with the
# environment as it is, its packages at that address and $TEST_FEATURES (tests/update_board.py).
set -eu
[ $# -eq 3 ] || { sed -n '2,25p' "$0" >&2; exit 2; }
RELEASES=https://github.com/exa-pub/microstation/releases
IMAGE=$1 VERSION=${2#v}
OUT=$(mkdir -p "$3" && cd "$3" && pwd)
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
[ -n "${TEST_RELEASES:-}" ] || grep -qx -- "$IMAGE" images.txt || { echo "release.sh: no image $IMAGE (images.txt)" >&2; exit 2; }
boards() { (cd ../tools/boarddesc && CARGO_TARGET_DIR=../../.target/boarddesc cargo run -q --example image -- "$IMAGE" "$@"); }
BOARDS=$(boards) OLD=$(boards without-id)
SOC=$(boards build | awk 'NR == 1 { print $2 }')
if [ -n "${TEST_RELEASES:-}" ]; then
    RELEASES=$TEST_RELEASES
else
    for var in $(env | sed -n 's/^\(STATION_[A-Z0-9_]*\)=.*/\1/p'); do
        [ "$var" = STATION_BUILD_UNIX ] || unset "$var"
    done
fi
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$PWD/target/$IMAGE} CARGO_PROFILE_RELEASE_DEBUG=0
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
# (it refuses an image without 32 KiB to spare in a slot)
STATION_FW_VERSION=$VERSION PADDING=no OUT="$WORK/m.bin" ./build.sh "$IMAGE" ${TEST_FEATURES:+--features "$TEST_FEATURES"}
. "$HOME/export-esp.sh"
case $SOC in
    esp32p4) TARGET=riscv32imafc-unknown-none-elf OBJCOPY=riscv32-esp-elf-objcopy ;;
    *) TARGET=xtensa-$SOC-none-elf OBJCOPY=xtensa-$SOC-elf-objcopy ;;
esac
$OBJCOPY --only-keep-debug "$CARGO_TARGET_DIR/$TARGET/release/station-fw" "$OUT/$IMAGE-$VERSION.elf"
for merged in "$WORK"/m-*mb.bin; do
    mb=${merged##*m-}
    head -c 36864 "$merged" >"$OUT/$IMAGE-$VERSION-boot-$mb"
done

FWPACK=${FWPACK:-}
if [ -z "$FWPACK" ]; then
    # (from its own directory: this one's cargo configuration is the firmware's)
    (cd ../tools/fwpack && env -u CARGO_PROFILE_RELEASE_DEBUG cargo build -q --release --locked --target-dir ../../.target/fwpack)
    FWPACK=../.target/fwpack/release/fwpack
fi
# (the version comes from the image's own application descriptor)
package() {
    id=$1 manifest=$2; shift 2
    "$FWPACK" pack --image "$WORK/m.app.bin" --chip "$SOC" --for "$id" --build "$VERSION" -o "$OUT/$id-$VERSION.gbfw" "$@"
    "$FWPACK" verify --for "$id" --chip "$SOC" "$OUT/$id-$VERSION.gbfw" >/dev/null
    "$FWPACK" manifest --base-url "$RELEASES/download/v$VERSION" -o "$OUT/$manifest" "$OUT/$id-$VERSION.gbfw"
}
package "$IMAGE" "$IMAGE-$VERSION.manifest.json" --boards "$BOARDS"
for id in $OLD; do
    package "$id" "manifest-$id.json"
    mb=$(sed -n 's/^flash_mb *= *\([0-9]*\).*/\1/p' "../boards/$id/board.toml")
    cp "$WORK/m-${mb}mb.bin" "$OUT/$id-$VERSION-full.bin"
done
