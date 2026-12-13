# tools/hw

Bench scripts for real boards: hold a console, send commands, decode `bringup` dumps
(screenshots, heap tags).

**Not here:** flashing (`firmware/flash-ws.sh`, espflash).

**Layer:** host tools, stdlib plus pyserial.

Waveshare: only `ws.py run LOG`, `ws.py send CMD`, `ws.py reset`, `ws.py quit`; other monitors
reset the board into a download-mode loop. Board addresses go in `boards.env` (see
`boards.env.example`).
