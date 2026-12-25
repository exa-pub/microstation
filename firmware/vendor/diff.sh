#!/bin/sh
# Regenerate vendor/<crate>.patch: the full difference between each vendored crate and the
# release it was copied from, as published on crates.io.
#
#   ./diff.sh            # all crates of the table below
#   ./diff.sh esp-hal    # one patch file
#
# The published crate is taken from cargo's registry cache (~/.cargo/registry/cache/*/NAME-
# VERSION.crate; if it is not there, `cargo fetch` in a crate that still depends on the
# crates.io original puts it there, e.g. ../../crates/apprt for the wasm runtime, or save
# https://crates.io/api/v1/crates/NAME/VERSION/download under that name). Its SHA-256 must
# be the one recorded here (the checksum of the crates.io index, as a Cargo.lock has it):
# with another file the script stops and writes nothing.
#
# mode "whole": every file counts (added, removed, changed).
# mode "kept":  only the files that exist in the vendored copy are compared; what was left
#               out on purpose (tests, benches, examples: README.md) is not a difference.
# The LICENSE* files are never compared: some published crates leave them out, and the vendored
# copy carries them (taken from the upstream repository, unchanged; see THIRD_PARTY.md).
set -eu
cd "$(dirname "$0")"

# patch file | directory | crate-version | sha256 of the .crate file | mode
TABLE='
esp-hal.patch     esp-hal     esp-hal-1.2.3       29af83596922b5e0b27aa1498951a6e8e22587b832ca7d1375a8eaaf3f53e5c9  whole
esp-radio.patch   esp-radio   esp-radio-1.0.0-beta.1  50247f4e91000fc87661e77254126c74acc4535f822ee247f7778807202dc938  whole
esp-radio-rtos-driver.patch  esp-radio-rtos-driver  esp-radio-rtos-driver-0.4.2  27d3ad9d7ed96260566acd1a69a908ff805cfaa73a936ae445c1252e1ec983be  whole
esp-println.patch  esp-println  esp-println-0.18.0  ebf772a41bc642b57399632aa06ab55391de35b2b8fcbb1b270d282fbd0fe5ff  whole
mbedtls-rs.patch  mbedtls-rs  mbedtls-rs-0.4.0    bfbde06c2a4001377fdda0b9ab44b27d69dc01e7dea225c1ba7df7aff0ef0d96  whole
wasmparser.patch  wasmparser  wasmparser-0.228.0  4abf1132c1fdf747d56bbc1bb52152400c70f336870f968b85e89ea422198ae3  kept
wasmi.patch       wasmi       wasmi-2.0.5         406e07c65b4c51dfeea29dda06f71ea75e1ae25b94bace2796c49ccfac6e09fe  kept
wasmi.patch       wasmi_ir    wasmi_ir-2.0.5      98aba37942d3cdf12c2abfa986dd4f7f7c47bec56c6d2e550cff86b5c27e0d5a  kept
'

want=${1:-}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/out"
status=0
echo "$TABLE" | while read -r patch dir crate sum mode; do
    [ -n "$patch" ] || continue
    [ -z "$want" ] || [ "$want" = "${patch%.patch}" ] || [ "$want" = "$dir" ] || continue
    file=$(ls "$HOME"/.cargo/registry/cache/*/"$crate.crate" 2>/dev/null | head -1)
    [ -n "$file" ] || { echo "diff.sh: $crate.crate is not in cargo's registry cache" >&2; exit 1; }
    have=$(sha256sum "$file" | cut -d' ' -f1)
    [ "$have" = "$sum" ] || { echo "diff.sh: $file has SHA-256 $have, not $sum: not the published $crate" >&2; exit 1; }
    mkdir -p "$tmp/a" "$tmp/b"
    tar -xzf "$file" -C "$tmp/a"
    mv "$tmp/a/$crate" "$tmp/a/$dir" 2>/dev/null || true
    ln -s "$PWD/$dir" "$tmp/b/$dir"
    # the files that differ (labels instead of timestamps: the patch must not change when
    # nothing changed)
    if [ "$mode" = whole ]; then
        (cd "$tmp" && diff -rqN -x 'LICENSE*' "a/$dir" "b/$dir" || true) | sed -n 's/^Files a\/\(.*\) and b\/.* differ$/\1/p' > "$tmp/list"
    else
        (cd "$PWD/$dir" && find . -type f ! -name 'LICENSE*' | sed 's/^\.\///' | sort) > "$tmp/all"
        : > "$tmp/list"
        while read -r f; do
            cmp -s "$tmp/a/$dir/$f" "$dir/$f" 2>/dev/null || echo "$dir/$f" >> "$tmp/list"
        done < "$tmp/all"
    fi
    : > "$tmp/one"
    while read -r f; do
        old="$tmp/a/$f"
        [ -f "$old" ] || old=/dev/null
        new="$f"
        [ -f "$new" ] || new=/dev/null
        diff -u --label "a/$f" --label "b/$f" "$old" "$new" >> "$tmp/one" || true
    done < "$tmp/list"
    cat "$tmp/one" >> "$tmp/out/$patch"
    echo "$dir: $(wc -l < "$tmp/list" | tr -d ' ') file(s) differ from $crate"
    rm -rf "$tmp/a" "$tmp/b"
done || status=$?
[ "$status" = 0 ] || exit "$status"
for p in "$tmp"/out/*.patch; do
    [ -e "$p" ] || continue
    cp "$p" "$(basename "$p")"
done
