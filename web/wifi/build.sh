#!/bin/sh
# Build the WiFi setup page into web/wifi/dist/:
#
#   dist/index.html   the whole page in ONE file (CSS, JS and the WebAssembly
#                     module inlined as base64) - this is all you need to host
#   dist/sonic.wasm   the bare module (used by the node end-to-end test)
#
# Requirements: cargo with the wasm32-unknown-unknown target
# (`rustup target add wasm32-unknown-unknown`), plus POSIX sh, awk and base64.
# wasm-opt is used if it happens to be installed.
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)
CRATE="$ROOT/crates/sonic-wasm"
TARGET_DIR="${SONIC_WASM_TARGET_DIR:-$CRATE/target}"
DIST="$HERE/dist"

PATH="$HOME/.cargo/bin:$PATH"
export PATH

# Panic messages name their source files: keep the build machine's paths out of
# the module (the repository becomes ".", the home directory "~").
RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME=~ --remap-path-prefix=$ROOT=."
export RUSTFLAGS

# Size-optimised profile, forced through the environment so that it also
# applies when the crate is a member of a workspace with other settings.
CARGO_PROFILE_RELEASE_OPT_LEVEL=s \
CARGO_PROFILE_RELEASE_LTO=true \
CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
CARGO_PROFILE_RELEASE_PANIC=abort \
CARGO_PROFILE_RELEASE_STRIP=true \
cargo build --release --target wasm32-unknown-unknown \
    --manifest-path "$CRATE/Cargo.toml" --target-dir "$TARGET_DIR"

WASM="$TARGET_DIR/wasm32-unknown-unknown/release/sonic_wasm.wasm"
mkdir -p "$DIST"
if command -v wasm-opt >/dev/null 2>&1; then
    wasm-opt -Os "$WASM" -o "$DIST/sonic.wasm"
else
    cp "$WASM" "$DIST/sonic.wasm"
fi

# Assemble the single-file page: marker lines in the template are replaced by
# the glue script and the base64 of the module.
awk -v glue="$HERE/src/sonic-glue.js" -v wasm="$DIST/sonic.wasm" '
    $0 == "@@SONIC_GLUE@@" {
        while ((getline line < glue) > 0) print line
        close(glue)
        next
    }
    $0 == "@@WASM_BASE64@@" {
        fflush()
        system("base64 < \"" wasm "\" | tr -d \"\\n\"")
        print ""
        next
    }
    { print }
' "$HERE/src/index.html" > "$DIST/index.html"

if grep -q '@@' "$DIST/index.html"; then
    echo "build.sh: template markers were not replaced" >&2
    exit 1
fi

printf 'built %s (%s bytes), wasm %s bytes\n' \
    "$DIST/index.html" "$(wc -c < "$DIST/index.html" | tr -d ' ')" "$(wc -c < "$DIST/sonic.wasm" | tr -d ' ')"
