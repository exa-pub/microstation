#!/bin/sh
# The emulator evidence for crates/fwupdate: the real ESP-IDF second-stage bootloader (the one
# espflash flashes) and the real flash driver (esp-storage) in m5emu, with a small probe
# firmware (otaprobe/) that runs the fwupdate crate.
#
#   emu/run.sh [WORKDIR]         everything; results go to WORKDIR/evidence/
#   M5EMU=/path/to/m5emu         the emulator binary (it is only run, never built)
#   RESET_ROUNDS=40              rounds of the random power-on reset test (0 = skip)
#
# 1. matrix:  21 hand-made otadata / slot situations; the bootloader model in
#             src/sim.rs must predict the booted slot and the otadata bytes afterwards
# 2. chains:  update, crash + rollback, no network + reject, image refused by the bootloader
# 3. resets:  power-on resets at random moments while an update is installed
#
# Needs: the esp Rust toolchain, espflash, python3. Uses port 18510. Builds go to WORKDIR
# (about 1.5 GB; delete it afterwards).
set -e
HERE=$(dirname "$(readlink -f "$0")")
CRATE=$(dirname "$HERE")
ROOT=$(dirname "$(dirname "$CRATE")")
WORK=${1:-${TMPDIR:-/tmp}/fwupdate-emu}
export M5EMU=${M5EMU:-m5emu}
export PATH="$HOME/.cargo/bin:$PATH"
. "$HOME/export-esp.sh"
mkdir -p "$WORK/out" "$WORK/evidence"
cd "$WORK"

echo "== host tools"
(cd "$ROOT/tools/fwpack" && CARGO_TARGET_DIR="$WORK/target-host" cargo build -q)
FWPACK="$WORK/target-host/debug/fwpack"

echo "== probe firmware"
export CARGO_TARGET_DIR="$WORK/target"
for spec in 1.0.0:good 1.1.0:good 1.2.0:crash 1.3.0:nonet 1.4.0:good; do
    ver=${spec%%:*}; beh=${spec##*:}
    (cd "$HERE/otaprobe" && PROBE_VERSION=$ver PROBE_BEHAVIOUR=$beh cargo build -q --release --bin otaprobe)
    cp "$WORK/target/xtensa-esp32-none-elf/release/otaprobe" "out/probe-$ver.elf"
    espflash save-image --chip esp32 --flash-size 16mb --flash-mode dio --flash-freq 40mhz \
        "out/probe-$ver.elf" "out/probe-$ver.bin" >/dev/null 2>&1
    # (no --version: fwpack takes it from the image's application descriptor)
    (cd out && "$FWPACK" pack --image "probe-$ver.bin" --board core2-v13 \
        --build "probe $ver $beh" -o "core2-v13-$ver.gbfw" >/dev/null)
done
# the factory flash: bootloader + partition table + 1.0.0 in ota_0, the rest blank
espflash save-image --chip esp32 --merge --flash-size 16mb --flash-mode dio --flash-freq 40mhz \
    --partition-table "$HERE/otaprobe/partitions.csv" out/probe-1.0.0.elf out/factory.bin >/dev/null 2>&1
# a package whose image the bootloader will refuse (the package hash is right)
python3 - <<'PY'
d = bytearray(open("out/probe-1.4.0.bin", "rb").read()); d[0x3000] ^= 0x5A
open("out/probe-1.4.0-broken.bin", "wb").write(d)
PY
(cd out && "$FWPACK" pack --image probe-1.4.0-broken.bin --board core2-v13 --version 1.4.0 \
    --build "broken image" --allow-invalid-image -o core2-v13-1.4.0-broken.gbfw >/dev/null 2>&1)

echo "== 1. bootloader model against the real bootloader"
(cd "$CRATE" && CARGO_TARGET_DIR="$WORK/target-host" cargo run -q --features sim --example flashimg -- \
    "$WORK/out/factory.bin" "$WORK/out/probe-1.4.0.bin" "$WORK/matrix" >/dev/null)
python3 "$HERE/matrix.py" matrix | tee "$WORK/evidence/matrix.txt"

echo "== 2. update chains"
python3 "$HERE/chain.py" | tee "$WORK/evidence/chains.txt"

if [ "${RESET_ROUNDS:-40}" != 0 ]; then
    echo "== 3. random resets during an installation"
    python3 "$HERE/resets.py" "${RESET_ROUNDS:-40}" | tee "$WORK/evidence/resets.txt"
fi

echo "== done; evidence in $WORK/evidence"
