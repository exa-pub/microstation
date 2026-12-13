#!/bin/sh
# The flasher's tests: unit tests, then the page in headless Chrome with a fake board and a
# mocked GitHub (Chrome: $CHROME, else google-chrome or chromium in PATH).
#
#   web/flash/test/run.sh                 the tests
#   web/flash/test/run.sh --shots DIR     also screenshots of every state, both themes
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
cd "$HERE/.."
node --test test/unit.test.mjs
node test/ui.mjs "$@"
