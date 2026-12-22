#!/bin/sh
# The release files of one board; the CI publishes all but the application image, with the
# ELFs of the released boards in one zip (.github/workflows/ci.yml, docs/development.md):
#
#   ./release.sh BOARD VERSION OUTDIR
#
#   BOARD     the board's id (`BoardCaps.id`, its directory under boards/)
#   VERSION   0.3.1 (a release), 0.3.1-rc.2 (a candidate) or 0.3.1-g1a2b3c4 (a pull request: a
#             development build); a leading v is dropped
#   OUTDIR    receives, with ID the board id and V the version:
#     ID-V-full.bin   merged image (bootloader, partition table, application): first install,
#                     written at 0x0 (espflash write-bin 0x0 FILE)
#     ID-V-app.bin    the application image alone (an OTA slot's contents)
#     ID-V.gbfw       the update package (tools/fwpack)
#     ID-V.elf        the program with its symbols, for crash backtraces (addr2line)
#     manifest-ID.json  the update manifest: what stations find in the latest release or in
#                     the rolling `rc` (.../releases/latest/download/manifest-ID.json); it names
#                     the package by this release's own URL, valid when a newer one is out
#
# The build is the production one: this board's default update address (platform/update.rs),
# nothing from the build machine's environment that tests use.
set -eu
[ $# -eq 3 ] || { sed -n '2,21p' "$0" >&2; exit 2; }
RELEASES=https://github.com/exa-pub/microstation/releases
ID=$1 VERSION=${2#v}
OUT=$(mkdir -p "$3" && cd "$3" && pwd)
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
DESC=../boards/$ID/board.toml
[ -f "$DESC" ] || { echo "release.sh: no board $ID (boards/<id>/board.toml)" >&2; exit 2; }
SOC=$(sed -n 's/^soc *= *"\(.*\)".*/\1/p' "$DESC")
case $SOC/$(sed -n 's/^flash_mb *= *\([0-9]*\).*/\1/p' "$DESC") in
    esp32p4/*) TABLE=partitions-p4.csv ;;
    */8) TABLE=partitions-8mb.csv ;;
    *) TABLE=partitions.csv ;;
esac
case $SOC in
    esp32p4) TARGET=riscv32imafc-unknown-none-elf ;;
    *) TARGET=xtensa-$SOC-none-elf ;;
esac
if [ "$ID" = core2-v13 ]; then
    ELF=${CARGO_TARGET_DIR:-target}/$TARGET/release/station-fw
else
    ELF=${CARGO_TARGET_DIR:-target/$ID}/$TARGET/release/station-fw
fi
for var in $(env | sed -n 's/^\(STATION_[A-Z0-9_]*\)=.*/\1/p'); do
    [ "$var" = STATION_BUILD_UNIX ] || unset "$var"
done
BASE="$OUT/$ID-$VERSION"
STATION_FW_VERSION=$VERSION PADDING=no OUT="$BASE-full.bin" APP="$BASE-app.bin" ./build.sh "$ID"
rm -f "$BASE-full.bin.table"
cp "$ELF" "$BASE.elf"

# the image must fit the OTA slot of the partition table it ships with
SLOT=$(awk -F, '$1 ~ /^ota_1/ { gsub(/ /, "", $5); print $5 }' "$TABLE")
SIZE=$(wc -c < "$BASE-app.bin" | tr -d ' ')
if [ -z "$SLOT" ] || [ "$SIZE" -gt $((SLOT)) ]; then
    echo "release.sh: the $ID image is $SIZE bytes, its slot ${SLOT:-unknown}" >&2
    exit 1
fi
echo "$ID $VERSION: image $SIZE of $((SLOT)) bytes ($(( (SLOT - SIZE) / 1024 )) KiB free in the slot)"

# the update package (the version comes from the image's own application descriptor)
FWPACK=${FWPACK:-}
if [ -z "$FWPACK" ]; then
    # (from its own directory: this one's cargo configuration is the firmware's)
    (cd ../tools/fwpack && cargo build -q --release --locked --target-dir ../../.target/fwpack)
    FWPACK=../.target/fwpack/release/fwpack
fi
"$FWPACK" pack --image "$BASE-app.bin" --chip "$SOC" --board "$ID" --build "$VERSION" -o "$BASE.gbfw"
"$FWPACK" verify --board "$ID" --chip "$SOC" "$BASE.gbfw" >/dev/null
"$FWPACK" manifest --base-url "$RELEASES/download/v$VERSION" -o "$OUT/manifest-$ID.json" "$BASE.gbfw"
