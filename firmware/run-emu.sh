#!/bin/sh
# Build the firmware and run it in m5emu (web UI and API on http://127.0.0.1:$PORT/).
#
#   ./run-emu.sh                 # port 18100, flash kept in target/emu-flash.bin between runs
#   PORT=18105 ./run-emu.sh --fast
#   FRESH=1 ./run-emu.sh         # forget the saved flash (first boot again)
#
# The firmware's log is this script's stdout; the emulator's own messages go to stderr.
# Type console commands (`mem`, `time`, `tls HOST PORT`, `panic`) through the web page's serial
# box or:  curl -d '{"t":"serial","line":"mem"}' http://127.0.0.1:$PORT/api/command
# The emulated access point is "M5EMU" / "m5emu-wifi"; to enter that password by sound use
# tests/ (see tests/README.md) or the web page's microphone.
set -e
cd "$(dirname "$0")"
M5EMU=${M5EMU:-m5emu}
PORT=${PORT:-18100}
FLASH=target/emu-flash.bin
./build.sh >&2
[ -n "$FRESH" ] && rm -f "$FLASH"
if [ -f "$FLASH" ]; then
    # keep the settings partition of the previous run, replace the rest with the new image
    python3 - "$FLASH" target/core2-v13.bin <<'PY'
import sys
old, new = open(sys.argv[1], "rb").read(), bytearray(open(sys.argv[2], "rb").read())
new[0x820000:0x840000] = old[0x820000:0x840000]
open(sys.argv[1], "wb").write(new)
PY
else
    cp target/core2-v13.bin "$FLASH"
fi
exec "$M5EMU" --device core2-v1.3 --port "$PORT" --flash "$FLASH" "$@"
