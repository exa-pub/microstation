#!/bin/sh
# The m5emu that tests/boards.py runs: exa-pub/m5emu (a SHA-256 repository) at the pinned
# commit, the mask ROMs built in (`embed-rom`). Needs git, curl and the stable Rust toolchain.
#
#   tools/ci/m5emu.sh DIR       # -> DIR/m5emu (sources in DIR/src)
set -eu
COMMIT=0762fbb0e0df47ad8e2569567d9bf18b620da041a0e295809365754d242eb490   # v0.8.0
[ $# -eq 1 ] || { sed -n '2,6p' "$0" >&2; exit 2; }
DIR=$(mkdir -p "$1" && cd "$1" && pwd)
rm -rf "$DIR/src"
mkdir "$DIR/src"
cd "$DIR/src"
git init -q --object-format=sha256
git fetch -q --depth 1 https://github.com/exa-pub/m5emu "$COMMIT"
git checkout -q FETCH_HEAD
sh scripts/fetch-rom.sh rom
cargo build --release --locked -p m5emu --features embed-rom
cp target/release/m5emu "$DIR/m5emu"
"$DIR/m5emu" --version
