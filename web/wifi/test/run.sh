#!/bin/sh
# Build the page and run the web end-to-end tests:
#   wasm encoder under node  ->  WAV  ->  native Rust receiver.
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../../.." && pwd)
PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"
export PATH
"$HERE/../build.sh"
cd "$ROOT/crates/sonic"
SONIC_REQUIRE_WEB=1 cargo test --release --features sim --test web_e2e -- --nocapture
