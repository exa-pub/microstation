#!/bin/sh
# The m5emu that tests/boards.py runs: exa-pub/m5emu (a SHA-256 repository) at the pinned
# commit, with this directory's patches (m5emu-*.patch, proposed upstream), the mask ROMs built
# in (`embed-rom`). Needs git, curl and the stable Rust toolchain.
#
#   tools/ci/m5emu.sh DIR       # -> DIR/m5emu (sources in DIR/src)
set -eu
COMMIT=4ad4e592155538fcd8ec2bebe5e6214dc3008e1ebafb881850d0ab7e9ec2c127   # v0.6.0
[ $# -eq 1 ] || { sed -n '2,7p' "$0" >&2; exit 2; }
HERE=$(cd "$(dirname "$0")" && pwd)
DIR=$(mkdir -p "$1" && cd "$1" && pwd)
rm -rf "$DIR/src"
mkdir "$DIR/src"
cd "$DIR/src"
git init -q --object-format=sha256
git fetch -q --depth 1 https://github.com/exa-pub/m5emu "$COMMIT"
git checkout -q FETCH_HEAD
for p in "$HERE"/m5emu-*.patch; do git apply "$p"; done
sh scripts/fetch-rom.sh rom
cargo build --release --locked -p m5emu --features embed-rom
cp target/release/m5emu "$DIR/m5emu"
"$DIR/m5emu" --version
