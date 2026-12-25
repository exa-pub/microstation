#!/bin/bash
# The board images of one CI shard (.github/workflows/boards.yml), the bring-up ones on a
# restored dependency build (docs/decisions/ci-boards.md).
#
# A name of firmware/images.txt stands for that shared image wherever a board's id does.
#
#   tools/ci/boards.sh check            # every board compiles, production and bring-up
#                                       # (firmware/check.sh); nothing is linked
#   tools/ci/boards.sh sources DIR...   # before building: files the restored builds saw (every
#                                       # file without one) get an old time, so cargo rebuilds
#                                       # only what changed since
#   tools/ci/boards.sh link             # SOC, PROD, BRINGUP (board ids), PROD_DIR, BRINGUP_DIR
#                                       # (target directories), BRINGUP_HIT (`true`: restored
#                                       # exactly), JOBS (links at once, default nproc)
#   tools/ci/boards.sh files            # SOC, BOARDS, VERSION, DIST: the release files of those
#                                       # boards (.github/workflows/board-files.yml), built from
#                                       # the sources: the dependencies once, for all of them
#   tools/ci/boards.sh save DIR         # before saving: without the boards' own crate, with the
#                                       # list of the sources it was built from
#
# Production images go to .target/boards/prod/ID.bin and are checked against their OTA slot;
# bring-up images to .target/boards/ID.bin (tests/boards.py --no-build). Every image is linked
# in its own copy of the dependency build: one link is one thread (fat LTO).
set -euo pipefail
cd "$(dirname "$0")/../.."
ROOT=$PWD
OLD=946684800  # 2000-01-01: older than any build

# the boards' own crate (station-fw), which every board rebuilds
prune() {
    rm -rf "$1"/{,*/}release/{deps/station_fw-*,.fingerprint/station-fw-*,build/station-fw-*,station-fw,station-fw.d,incremental}
}

sources() {
    local cur common
    cur=$(mktemp) common=$(mktemp)
    git ls-files -s | sort >"$cur"
    cp "$cur" "$common"
    for d in "$@"; do
        [ -f "$d/sources.txt" ] || continue
        comm -12 "$common" <(sort "$d/sources.txt") >"$common.n" && mv "$common.n" "$common"
    done
    # (also without a restored build: a build script without rerun-if-changed is fingerprinted
    # by its package's newest file time, which must be the same in the build that is saved)
    cut -f2 "$common" | tr '\n' '\0' | xargs -0 -r touch -h -d "@$OLD" --
    echo "$(wc -l <"$common") of $(wc -l <"$cur") files unchanged since the restored builds"
    rm -f "$cur" "$common"
}

save() {
    prune "$1"
    git ls-files -s >"$1/sources.txt"
    du -sh "$1"
}

OUT=$ROOT/.target/boards
LOGS=$ROOT/.target/ci/logs
RESULTS=$LOGS/results

# one image: mode (prod, bringup), board id, target directory
image() {
    local mode=$1 id=$2 dir=$3 t0=$SECONDS size= slot= ok=ok
    local log=$LOGS/$id.$mode.log
    if [ "$mode" = prod ]; then
        CARGO_TARGET_DIR=$dir PADDING=no OUT=$OUT/prod/$id.bin firmware/build.sh "$id" >"$log" 2>&1 || ok=FAIL
        if [ $ok = ok ] && [ ! -d "boards/$id" ]; then
            # (a shared image: build.sh checks its slots and the room in them)
            size=$(stat -c %s "$OUT/prod/$id.app.bin")
            slot=$((size + 1024 * $(sed -n 's/.* \([0-9]*\) KiB free in the smallest slot$/\1/p' "$log")))
        elif [ $ok = ok ]; then
            # (as firmware/release.sh: the OTA slot of the table it ships with)
            local table=partitions.csv
            grep -q '^flash_mb *= *8' "boards/$id/board.toml" && table=partitions-8mb.csv
            [ "$SOC" = esp32p4 ] && table=partitions-p4.csv
            slot=$(awk -F, '$1 ~ /^ota_1/ { gsub(/ /, "", $5); print $5 }' "firmware/$table")
            size=$(stat -c %s "$OUT/prod/$id.app.bin")
            [ "$size" -le $((slot)) ] || { ok=FAIL; echo "image $size bytes, slot $((slot))" >>"$log"; }
            slot=$((slot))
        fi
    elif [ "$mode" = files ]; then
        # (its own directory first: DIST gets only what is complete)
        local tmp=$DIST/.$id
        CARGO_TARGET_DIR=$dir firmware/release.sh "$id" "$VERSION" "$tmp" >"$log" 2>&1 || ok=FAIL
        if [ $ok = ok ]; then
            size=$(stat -c %s "$tmp/$id-${VERSION#v}-app.bin")
            # the symbols for backtraces, without the image that the other files carry
            "$OBJCOPY" --only-keep-debug "$tmp/$id-${VERSION#v}.elf" && rm "$tmp/$id-${VERSION#v}-app.bin" \
                && mv "$tmp"/* "$DIST/" || ok=FAIL
        fi
        rm -rf "$tmp"
    elif [ "$mode" = check ]; then
        CARGO_TARGET_DIR=$dir firmware/check.sh "$id" >"$log" 2>&1 || ok=FAIL
    else
        local extra=(--features bringup)
        CARGO_TARGET_DIR=$dir OUT=$OUT/$id.bin firmware/build.sh "$id" "${extra[@]}" >"$log" 2>&1 || ok=FAIL
        [ $ok = ok ] && size=$(stat -c %s "$OUT/$id.app.bin")
    fi
    local free=
    [ -n "$slot" ] && [ -n "$size" ] && free=$(( (slot - size) / 1024 ))
    echo "| $id | $mode | $size | $slot | $free | $((SECONDS - t0)) | $ok |" >>"$RESULTS"
    echo "$id $mode: $ok in $((SECONDS - t0)) s${size:+, $size bytes}${free:+, $free KiB free}"
}

# what failed, by name, with the end of its log
failures() {
    local f
    for f in $(grep '| FAIL |' "$RESULTS" | awk -F' *\\| *' '{ print $2 "." $3 }'); do
        echo "::error::$f failed"
        echo "::group::$f (failed)"
        tail -n 80 "$LOGS/$f.log"
        echo "::endgroup::"
    done
}

# the images of one slot, one after the other
worker() {
    local mode=$1 dir=$2
    shift 2
    for id in "$@"; do image "$mode" "$id" "$dir"; done
}

# MODE for the boards of `ids`, one per core at once. The first COUNT compile the dependencies,
# which are then copied: one cargo per directory.
spread() {
    local mode=$1 base=$2 count=$3 jobs=${JOBS:-$(nproc)} k i
    worker "$mode" "$base" "${ids[@]:0:count}"
    ids=("${ids[@]:count}")
    [ "$jobs" -le ${#ids[@]} ] || jobs=${#ids[@]}
    prune "$base"
    for ((k = 1; k < jobs; k++)); do cp -a "$base" "$base.$k" & done
    wait
    for ((k = 0; k < jobs; k++)); do
        local dir=$base mine=()
        [ $k -eq 0 ] || dir=$base.$k
        for ((i = k; i < ${#ids[@]}; i += jobs)); do mine+=("${ids[i]}"); done
        worker "$mode" "$dir" "${mine[@]}" &
    done
    wait
    rm -rf "$base".[0-9]*
}

check() {
    export CARGO_PROFILE_RELEASE_DEBUG=0
    mkdir -p "$LOGS"
    : >"$RESULTS"
    # (one board of each chip first)
    local ids=(core2-v13 cores3 p4-func-ev-v16) id
    for id in $(ls boards) $(cat firmware/images.txt); do
        [[ " ${ids[*]:0:3} " = *" $id "* ]] || ids+=("$id")
    done
    spread check "$ROOT/.target/ci/check" 3
    echo "### $(grep -c '| ok |' "$RESULTS") of $(ls boards | cat - firmware/images.txt | wc -l) boards and images compile" >>"${GITHUB_STEP_SUMMARY:-/dev/null}"
    failures
    ! grep -q '| FAIL |' "$RESULTS"
}

# The release files of BOARDS. A board that fails is reported and leaves the others' files.
files() {
    : "${SOC:?}" "${BOARDS:?}" "${VERSION:?}" "${DIST:?}"
    export CARGO_PROFILE_RELEASE_DEBUG=0  # (names in backtraces, no line numbers: docs/decisions/ci-boards.md)
    case $SOC in
        esp32p4) OBJCOPY=riscv32-esp-elf-objcopy ;;
        *) OBJCOPY=xtensa-$SOC-elf-objcopy ;;
    esac
    export PATH="$HOME/.cargo/bin:$PATH"
    . "$HOME/export-esp.sh"
    mkdir -p "$DIST" "$LOGS"
    : >"$RESULTS"
    (cd tools/fwpack && cargo build -q --release --locked --target-dir "$ROOT/.target/fwpack")
    export FWPACK=$ROOT/.target/fwpack/release/fwpack
    local ids
    read -ra ids <<<"$BOARDS"
    local want=${#ids[@]}
    spread files "$ROOT/.target/ci/files" 1
    {
        echo "### $SOC release files"
        echo
        echo "| Board | | Image, bytes | | | Seconds | Result |"
        echo "| --- | --- | ---: | --- | --- | ---: | --- |"
        sort "$RESULTS"
    } | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
    [ "$(grep -c '| ok |' "$RESULTS")" -eq "$want" ] && return 0
    failures
    return 1
}

link() {
    : "${SOC:?}" "${PROD_DIR:?}" "${BRINGUP_DIR:?}"
    export CARGO_PROFILE_RELEASE_DEBUG=0  # (nothing here is published: no debug information)
    mkdir -p "$OUT/prod" "$LOGS"
    : >"$RESULTS"
    local -a prod bringup
    read -ra prod <<<"${PROD:-}"
    read -ra bringup <<<"${BRINGUP:-}"
    local jobs=${JOBS:-$(nproc)} np=${#prod[@]} nb=${#bringup[@]} sp=0 sb=0
    local want=$((np + nb))
    # the links at once, shared by the two kinds in proportion
    if [ $np -gt 0 ] && [ $nb -gt 0 ]; then
        sp=$(( (jobs * np + (np + nb) / 2) / (np + nb) ))
        [ $sp -ge 1 ] || sp=1
        [ $sp -lt $jobs ] || sp=$((jobs - 1))
        sb=$((jobs - sp))
    elif [ $np -gt 0 ]; then sp=$jobs
    else sb=$jobs
    fi
    [ $sp -le $np ] || sp=$np
    [ $sb -le $nb ] || sb=$nb
    echo "$SOC: ${np} production and ${nb} bring-up images, $sp + $sb at once"

    # The first production image compiles its dependencies from the sources, the first bring-up
    # image what changed since the restored build; then they are copied.
    if [ $np -gt 0 ]; then
        image prod "${prod[0]}" "$PROD_DIR" & prod=("${prod[@]:1}")
    fi
    if [ $nb -gt 0 ] && [ "${BRINGUP_HIT:-}" != true ]; then
        image bringup "${bringup[0]}" "$BRINGUP_DIR" & bringup=("${bringup[@]:1}")
    fi
    wait
    local k
    prune "$PROD_DIR"
    prune "$BRINGUP_DIR"
    for k in $(seq 1 $((sp - 1))); do cp -a "$PROD_DIR" "$PROD_DIR.$k" & done
    for k in $(seq 1 $((sb - 1))); do cp -a "$BRINGUP_DIR" "$BRINGUP_DIR.$k" & done
    wait
    df -h . | tail -n 1
    for k in $(seq 0 $((sp - 1))); do
        local dir=$PROD_DIR; [ $k -eq 0 ] || dir=$PROD_DIR.$k
        local mine=() i
        for ((i = k; i < ${#prod[@]}; i += sp)); do mine+=("${prod[i]}"); done
        [ ${#mine[@]} -eq 0 ] || worker prod "$dir" "${mine[@]}" &
    done
    for k in $(seq 0 $((sb - 1))); do
        local dir=$BRINGUP_DIR; [ $k -eq 0 ] || dir=$BRINGUP_DIR.$k
        local mine=() i
        for ((i = k; i < ${#bringup[@]}; i += sb)); do mine+=("${bringup[i]}"); done
        [ ${#mine[@]} -eq 0 ] || worker bringup "$dir" "${mine[@]}" &
    done
    wait
    rm -rf "$PROD_DIR".[0-9]* "$BRINGUP_DIR".[0-9]*

    {
        echo "### $SOC images"
        echo
        echo "| Board | Image | Bytes | OTA slot | KiB free | Seconds | Result |"
        echo "| --- | --- | ---: | ---: | ---: | ---: | --- |"
        sort "$RESULTS"
    } | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
    local failed=0
    [ "$(wc -l <"$RESULTS")" -eq $want ] || { echo "$((want - $(wc -l <"$RESULTS"))) images without a result"; failed=1; }
    ! grep -q '| FAIL |' "$RESULTS" || failed=1
    [ $failed = 1 ] || echo "ok=true" >>"${GITHUB_OUTPUT:-/dev/null}"
    failures
    return $failed
}

case "${1:-}" in
    check) check ;;
    sources) shift; sources "$@" ;;
    link) link ;;
    files) files ;;
    save) save "$2" ;;
    *) sed -n '2,23p' "$0" >&2; exit 2 ;;
esac
