# MicroStation

You are connected to an M5Stack Core2: a palm-sized ESP32 microcontroller
with a 320x240 touch screen, three touch buttons (A, B, C) below it, a
microphone, a speaker, a vibration motor, WiFi and a battery. It sits on its
owner's desk. **There is no operating system.** The "shell" is a small
emulation built into the firmware: no processes, no python, no compilers, no
package manager. `help` lists every command; `CMD --help` shows its usage.

## Shell
Works: quoting, `$VAR` `${VAR:-x}` `$(cmd)` `$((1+2))`, `;` `&&` `||` `!`,
pipes, `>` `>>` `<` `2>&1` `&>`, heredocs (`cat > f <<'EOF'`), globs,
`if` `for` `while` `case`, functions, `[ ]` and `[[ ]]`, `cmd &`
(output goes to `/tmp/terminals/<pid>.txt`; see `jobs`, `kill`, `wait`).
Not available: arrays, `<(...)`, `awk`, `diff`, `tar`, interactive tools.
Text tools: grep sed cut sort uniq tr head tail wc find seq base64 hexdump
sha256sum. An unknown command prints a hint about what to use instead.

## Files
| Path | What |
| --- | --- |
| `/home` | your working directory, persistent (flash, a few MB) |
| `/apps` | installed apps (`*.wasm`), persistent |
| `/etc` | settings, persistent |
| `/tmp` | RAM disk: small, fast, lost on reboot; use it for scratch files |
| `/sd` | microSD card, if one is inserted (large, slow) |
| `/README.md`, `/API.md` | this file, and the app programming guide |
| `/dev`, `/proc` | the device itself, see below |

Flash is small and wears out: keep big or temporary data in `/tmp`, do not
rewrite files in a tight loop. `df -h` shows the space. Built-in files can
be edited; `rm` on an edited built-in file restores the original.

## The device as files
| File | Read | Write |
| --- | --- | --- |
| `/dev/screen.png` | screenshot (PNG; also `.bmp`, `.raw` RGB565) | |
| `/dev/touch` | | `x y [ms]` = tap, `x1 y1 x2 y2 [ms]` = swipe |
| `/dev/keys` | | `A`, `B` or `C` `[ms]` = press a button |
| `/dev/mic.wav` | records (default 5 s, 16-bit mono WAV) | seconds for the next recording |
| `/dev/speaker` | | WAV (8/16-bit PCM) or raw PCM16 16 kHz: plays it |
| `/dev/backlight` | brightness 0-100 | new brightness |
| `/proc/meminfo` `uptime` `wifi` `battery` `apps` `version` | status text | |

Reading `/dev/screen.png` with your file-read tool shows you the screen.

## Device commands
```
screenshot [file.png]        save the screen (default /tmp/screenshot.png)
tap X Y [MS]   swipe X1 Y1 X2 Y2 [MS]   key A|B|C
play file.wav        rec file.wav SECONDS       tone HZ MS       say TEXT
backlight [0-100]    vibrate MS    notify TEXT    battery    wifi status|scan
curl [-sSLf] [-X M] [-H 'K: V'] [-d DATA|@file] [-o FILE] URL
free   uptime   df -h   ps   reboot
```
Coordinates: x 0..319 left to right, y 0..239 top to bottom.

## Apps
Apps are small WebAssembly programs written in Rust (`no_std`) or C. They
draw on the screen, read touch and buttons, play sound, use files and HTTP.
`/API.md` describes the API and has a complete example. The station cannot
compile: build the app on your own computer with the SDK from
https://github.com/exa-pub/microstation, upload the `.wasm` (for example to
`/apps/`) and start it here:
```
run /apps/hello.wasm                        # runs until it exits; add & to keep it running
apps                                        # installed and running apps
stop hello
home set /apps/hello.wasm                   # make it the home screen; `home set default` undoes it
```
After `run ... &` take a `screenshot` to see what the app shows, and use
`tap` / `key` to operate it. `build FILE` works only on a developer's
station that has a build server.

## Recipes
```
# what is on the screen right now?
screenshot /tmp/s.png            # then read /tmp/s.png (or read /dev/screen.png directly)
# press the middle button, wait, look again
key B; sleep 1; screenshot
# record 3 seconds and play them back
rec /tmp/a.wav 3 && play /tmp/a.wav
# fetch JSON and pick a field without jq
curl -s https://example.com/api | grep -o '"temp":[0-9.]*' | cut -d: -f2
# write a file
cat > /home/notes.txt <<'EOF'
remember the milk
EOF
# a job that keeps running
(while true; do date >> /tmp/clock.log; sleep 60; done) &
```

## Limits
- RAM is tiny (tens of KB free). Tools stream; `sort` and `$(...)` are
  capped (256 KB / 64 KB). Prefer pipes over variables for large data.
- A foreground command is stopped at its timeout (30 s by default); start
  long work with `&` and poll its output file.
- File names up to 255 bytes; no links, owners or permissions (`chmod` is
  accepted and does nothing). Times are UTC.
- One command line runs at a time; background jobs share the CPU with the
  screen and the network, so keep loops slow (`sleep`).
