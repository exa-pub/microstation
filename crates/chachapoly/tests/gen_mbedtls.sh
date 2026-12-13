#!/bin/sh
# Builds gen_mbedtls.c against MbedTLS's own sources (those of the firmware's mbedtls-rs-sys)
# with the host's compiler and prints the reference lines: ./gen_mbedtls.sh > mbedtls.txt
set -e
cd "$(dirname "$0")"
M=$(ls -d "$HOME"/.cargo/registry/src/*/mbedtls-rs-sys-0.4.0/mbedtls | head -1)
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
cc -O1 -I"$M/include" -I"$M/library" -o "$T/gen" gen_mbedtls.c \
    "$M/library/chacha20.c" "$M/library/poly1305.c" "$M/library/chachapoly.c" \
    "$M/library/platform_util.c" "$M/library/constant_time.c"
"$T/gen"
