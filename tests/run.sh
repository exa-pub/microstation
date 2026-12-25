#!/bin/sh
# Emulator-driven end-to-end tests of the station firmware. One command:
#
#   tests/run.sh                 # stage 1 (WiFi): build everything needed, run all tests
#   tests/run.sh setup wrong     # only the tests whose names contain one of the words
#   SKIP_BUILD=1 tests/run.sh    # reuse the images and tools built last time
#   JOBS=2 tests/run.sh          # emulators in parallel (default 3)
#
#   tests/run.sh cloud           # stage 2 (sign-in, skill, remote computer) against tools/fakegrok
#   tests/run.sh cloud sign perm # only the cloud tests whose names contain one of the words
#   tests/run.sh cloud soak      # the cloud soak (opt-in; SOAK_MINUTES, default 30)
#
#   tests/run.sh stage3          # stage 3 (bots, chats, dictation, calls; apps) against fakegrok and buildsrv
#   tests/run.sh stage3 call     # only the stage-3 tests whose names contain one of the words
#
#   STATION_BOARD=p4-lcd-7b tests/run.sh stage3 call   # another board (tests/harness/board.py)
#   STATION_BOARD=p4-lcd-7b STATION_SHARED=p4 tests/run.sh stage3 call   # ... on its shared image
#   tests/run.sh stage4          # stage 4 (production's timing: slow watch, burst answers, long commands; voice features)
#
#   tests/run.sh update          # firmware self-update: four images (1.4.0, 1.5.0, 1.5.0-rc.1, a crashing 1.6.0), their
#                                # packages (tools/fwpack) and a static update server (crates/fwupdate/emu/serve.py)
#   tests/run.sh update rollback # only the update tests whose names contain one of the words
#
# Needs: the `esp` Rust toolchain (~/export-esp.sh), espflash, python3, and m5emu with the
# fixes listed in docs/development.md ($M5EMU, default:
# `m5emu` on the PATH). Ports used: 18110-18139 (emulators), 18180-18182 (time
# and TLS test servers on the docker0 address 172.17.0.1, where the emulated device reaches this
# host), 18160-18162 (fakegrok: HTTPS, HTTP, control; $FAKEGROK_PORT moves all three), 18175
# (buildsrv, stage 3; $BUILDSRV_PORT); the update suite: 18190-18197 (emulators) and 18198 (its
# update server, also on 172.17.0.1; $UPDATE_PORT).
# Evidence (screenshots, logs, the sounds played) lands in tests/evidence/<test>/.
set -e
ROOT=$(cd "$(dirname "$0")/.." && pwd)
export PATH="$HOME/.cargo/bin:$PATH"
HOST=${STATION_TEST_HOST:-172.17.0.1}
# Host tools are built into one shared directory (the firmware keeps firmware/target).
HOST_TARGET=${HOST_TARGET_DIR:-$ROOT/.target/host}
export HOSTSIM=${HOSTSIM:-$HOST_TARGET/release/hostsim}
export SONIC_CLI=${SONIC_CLI:-$HOST_TARGET/release/examples/sonic_cli}
export FAKEGROK=${FAKEGROK:-$HOST_TARGET/release/fakegrok}

host_tools() {
    echo "== host tools"
    (cd "$ROOT/tools/hostsim" && CARGO_TARGET_DIR="$HOST_TARGET" cargo build --release -q)
    (cd "$ROOT/crates/sonic" && CARGO_TARGET_DIR="$HOST_TARGET" cargo build --release -q --features sim --example sonic_cli)
}

if [ "$1" = update ]; then
    # ---- firmware self-update: fakegrok as the backend, a static server as the update source
    shift
    PORT=${FAKEGROK_PORT:-18160}
    STATE="$ROOT/tests/.fakegrok"
    export UPDATE_PORT=${UPDATE_PORT:-18198}
    UPD="$ROOT/tests/.cache/upd"
    FWPACK=${FWPACK:-$HOST_TARGET/release/fwpack}
    if [ -z "$SKIP_BUILD" ]; then
        host_tools
        echo "== fakegrok, fwpack"
        (cd "$ROOT/tools/fakegrok" && CARGO_TARGET_DIR="$HOST_TARGET" cargo build --release -q)
        (cd "$ROOT/tools/fwpack" && CARGO_TARGET_DIR="$HOST_TARGET" cargo build --release -q)
        [ -f "$STATE/ca.pem" ] || "$FAKEGROK" ca --state-dir "$STATE" >/dev/null
        rm -rf "$UPD"
        mkdir -p "$UPD"
        # Four versions of one tree. 1.6.0 panics when it is started on trial; 1.5.0-rc.1 is a
        # release candidate; 1.4.0 is built last: the tests start from its merged image. The ELF
        # of every image is kept (crash decoding: xtensa-esp32-elf-addr2line -e
        # tests/.cache/upd/station-fw-1.6.0.elf ...).
        for spec in 1.6.0:1 1.5.0: 1.5.0-rc.1: 1.4.0:; do
            ver=${spec%%:*}
            crash=${spec##*:}
            echo "== firmware $ver (backend and time from fakegrok at $HOST:$PORT, updates from http://$HOST:$UPDATE_PORT)"
            (cd "$ROOT/firmware" && env -u CARGO_TARGET_DIR STATION_API_BASE="https://$HOST:$PORT" STATION_WEB_BASE="https://$HOST:$PORT" \
                STATION_TEST_CA="$STATE/ca.pem" STATION_TIME_HOST="$HOST" STATION_TIME_PORT=$((PORT + 1)) STATION_TIME_PATH=/ \
                STATION_FW_VERSION="$ver" STATION_UPDATE_URL="http://$HOST:$UPDATE_PORT/releases" \
                STATION_UPDATE_FIRST_S=5 STATION_UPDATE_HEALTH_S=60 STATION_TEST_CRASH_ON_TRIAL="$crash" STATION_DIM=off \
                OUT="target/firmware-upd-$ver.bin" ./build.sh)
            cp "$ROOT/firmware/target/xtensa-esp32-none-elf/release/station-fw" "$UPD/station-fw-$ver.elf"
            "$FWPACK" pack --image "$ROOT/firmware/target/firmware-upd-$ver.app.bin" --board core2-v13 \
                --build "update test $ver" -o "$UPD/core2-v13-$ver.gbfw"
            "$FWPACK" verify "$UPD/core2-v13-$ver.gbfw" >/dev/null
            "$FWPACK" manifest -o "$UPD/manifest-$ver.json" "$UPD/core2-v13-$ver.gbfw" >/dev/null
        done
    fi
    export STATION_CLOUD_IMAGE="$ROOT/firmware/target/firmware-upd-1.4.0.bin"
    exec python3 "$ROOT/tests/e2e_update.py" "$@"
fi

if [ "$1" = cloud ] || [ "$1" = stage3 ] || [ "$1" = stage4 ]; then
    SUITE=$1
    shift
    PORT=${FAKEGROK_PORT:-18160}
    STATE="$ROOT/tests/.fakegrok"
    # the build server of the bot's `build` command: its address is compiled into the image too
    export BUILDSRV=${BUILDSRV:-$HOST_TARGET/release/buildsrv}
    export BUILDSRV_PORT=${BUILDSRV_PORT:-18175}
    BOARD=${STATION_BOARD:-core2-v13}
    cloud_image() {     # cloud_image OUT [VAR=VALUE…]: the cloud configuration, plus what is given
        out=$1
        shift
        # (STATION_DIM=off: the scripts wait for minutes and then tap, and the first touch on a
        # dimmed screen only wakes it; the one test of the dimming switches it on by console)
        # (STATION_UPDATE_URL=off: these suites have no update source; the placeholder host of
        # a production build would be looked up in the DNS of this machine's network)
        (cd "$ROOT/firmware" && env -u CARGO_TARGET_DIR STATION_API_BASE="https://$HOST:$PORT" STATION_WEB_BASE="https://$HOST:$PORT" \
            STATION_TEST_CA="$STATE/ca.pem" STATION_TIME_HOST="$HOST" STATION_TIME_PORT=$((PORT + 1)) STATION_TIME_PATH=/ \
            STATION_BUILD_URL="http://$HOST:$BUILDSRV_PORT" STATION_UPDATE_URL=off STATION_DIM=off "$@" OUT="$out" ./build.sh "${STATION_SHARED:-$BOARD}")
    }
    if [ -z "$SKIP_BUILD" ]; then
        host_tools
        echo "== fakegrok (the backend the cloud image talks to)"
        (cd "$ROOT/tools/fakegrok" && CARGO_TARGET_DIR="$HOST_TARGET" cargo build --release -q)
        # the CA is created once and kept: the image pins it
        [ -f "$STATE/ca.pem" ] || "$FAKEGROK" ca --state-dir "$STATE" >/dev/null
        if [ "$SUITE" = stage3 ] || [ "$SUITE" = stage4 ]; then
            echo "== wakeword-cli (picks the clips of the evaluation set the detector fires on)"
            (cd "$ROOT/crates/wakeword" && CARGO_TARGET_DIR="$HOST_TARGET" cargo build --release -q --features std --bin wakeword-cli)
        fi
        if [ "$SUITE" = stage3 ]; then
            echo "== buildsrv (the build server of the bot's \`build\` command)"
            (cd "$ROOT/tools/buildsrv" && CARGO_TARGET_DIR="$HOST_TARGET" cargo build --release -q)
        fi
        # built last: the ELF left in firmware/target belongs to this image
        echo "== firmware (cloud configuration: backend, login page and time from fakegrok at $HOST:$PORT, build server at $HOST:$BUILDSRV_PORT)"
        if [ -n "$STATION_SHARED" ]; then
            cloud_image "target/$STATION_SHARED-cloud.bin"
            MB=$(sed -n 's/^flash_mb *= *\([0-9]*\).*/\1/p' "$ROOT/boards/$BOARD/board.toml")
            cp "$ROOT/firmware/target/$STATION_SHARED-cloud-${MB}mb.bin" "$ROOT/firmware/target/$STATION_SHARED.$BOARD-cloud.bin"
            python3 "$ROOT/tools/boarddesc/board_id.py" "$BOARD" "$ROOT/firmware/target/$STATION_SHARED.$BOARD-cloud.bin"
        elif [ "$BOARD" = core2-v13 ]; then cloud_image target/firmware-cloud.bin; else cloud_image "target/$BOARD-cloud.bin"; fi
    fi
    # WiFi provisioning (once, cached in tests/.cache/) is done by e2e_cloud.py itself
    if [ "$SUITE" = stage3 ]; then exec python3 "$ROOT/tests/e2e_stage3.py" "$@"; fi
    if [ "$SUITE" = stage4 ]; then exec python3 "$ROOT/tests/e2e_stage4.py" "$@"; fi
    exec python3 "$ROOT/tests/e2e_cloud.py" "$@"
fi

if [ -z "$SKIP_BUILD" ]; then
    host_tools
    echo "== test certificates"
    sh "$ROOT/tests/harness/gen_certs.sh" "$ROOT/tests/.certs" "$HOST"
    echo "== firmware (test configuration: no backend, time from the test server, the test CA trusted, the console's probes)"
    (cd "$ROOT/firmware" && env -u CARGO_TARGET_DIR STATION_API_BASE=off STATION_TIME_HOST=$HOST STATION_TIME_PORT=${STATION_TIME_PORT:-18180} \
        STATION_TIME_PATH=/time STATION_TEST_CA="$ROOT/tests/.certs/test_ca.pem" STATION_UPDATE_URL=off STATION_DIM=off OUT=target/firmware-test.bin \
        ./build.sh --features console-probe)
fi
exec python3 "$ROOT/tests/e2e_wifi.py" "$@"
