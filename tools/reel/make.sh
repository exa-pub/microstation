#!/bin/sh
# Regenerates the README's demo (docs/media/demo.png, an animated PNG) from the real UI on
# five boards, one per UI profile.
#
#   tools/reel/make.sh                 # build, capture the boards (a few minutes), compose
#   SKIP_BUILD=1 tools/reel/make.sh    # reuse the tools and the image built last time
#   SKIP_CAPTURE=1 tools/reel/make.sh  # compose again from the last capture (story.txt edits)
#
# Needs what the emulator suites need (tests/run.sh): the `esp` toolchain, espflash, m5emu
# ($M5EMU) and the docker0 address 172.17.0.1. Ports: $REEL_PORT (default 20700) and the
# numbers above it listed in capture.py.
set -e
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
export PATH="$HOME/.cargo/bin:$PATH"
HOST=${STATION_TEST_HOST:-172.17.0.1}
PORT=$((${REEL_PORT:-20700} + 60))
HOST_TARGET=${HOST_TARGET_DIR:-$ROOT/.target/host}
export REEL_HOST_BIN=$HOST_TARGET/release
STATE=$ROOT/tests/.fakegrok
CAPTURE=$ROOT/.target/reel/capture

if [ -z "$SKIP_BUILD" ] && [ -z "$SKIP_CAPTURE" ]; then
    echo "== host tools"
    for t in tools/fakegrok tools/hostsim; do
        (cd "$ROOT/$t" && CARGO_TARGET_DIR="$HOST_TARGET" cargo build --release -q)
    done
    (cd "$ROOT/crates/sonic" && CARGO_TARGET_DIR="$HOST_TARGET" cargo build --release -q --features sim --example sonic_cli)
    [ -f "$STATE/ca.pem" ] || "$REEL_HOST_BIN/fakegrok" ca --state-dir "$STATE" >/dev/null
    echo "== firmware (cloud configuration, fakegrok at $HOST:$PORT)"
    (cd "$ROOT/firmware" && env -u CARGO_TARGET_DIR STATION_API_BASE="https://$HOST:$PORT" STATION_WEB_BASE="https://$HOST:$PORT" \
        STATION_TEST_CA="$STATE/ca.pem" STATION_TIME_HOST="$HOST" STATION_TIME_PORT=$((PORT + 1)) STATION_TIME_PATH=/ \
        STATION_UPDATE_URL=off STATION_DIM=off OUT=target/firmware-reel.bin ./build.sh)
fi
if [ -z "$SKIP_CAPTURE" ]; then
    echo "== capture"
    python3 "$ROOT/tools/reel/capture.py" "$CAPTURE"
fi
echo "== compose"
cd "$ROOT/tools/reel"
CARGO_TARGET_DIR="$ROOT/.target/reel" cargo run --release -q -- "$CAPTURE" "$ROOT/docs/media/demo.png"
