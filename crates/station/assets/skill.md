# MicroStation ({{board}})

Applies only to the computer labelled "{{label}}". If it is not in your machine list, ignore this skill.

The station is a palm-sized microcontroller on its owner's desk with a screen, sound and WiFi. You reach it like any connected computer: pick the machine with that label, then run commands and read, write or list files on it. It is NOT Linux. There is no operating system: the shell is an emulation inside the firmware with a fixed command set. Python, compilers, package managers and editors do not exist and cannot be installed.

## Before anything else
1. Run `help`: it lists every command. `help tap` or `tap --help` shows the usage of one.
2. Read `/README.md` (device guide with recipes). Read `/API.md` before writing an app.
3. An unknown command exits with 127 and a hint. Follow the hint; do not try other Linux tools.

## Device
- Board: {{board}}, chip {{chip}}. One small CPU runs the shell, screen, sound and network: everything is slow.
- Screen: {{screen}}.
- Input: {{input}}.
- Audio: {{audio}}.
- RAM: {{ram}}. Little is free for a command (`free` shows it): tools stream their data, but `sort` input and command substitution are capped (256 KB, 64 KB).
- Storage: {{storage}}. Only a few MB of the flash hold files (`df -h` shows it).

## Files
- `/home` (start directory), `/apps`, `/etc`: flash, persistent.
- `/tmp`: RAM disk, lost on reboot. Scratch files, downloads and logs go here.
- `/dev` and `/proc`: the device as files, for example `/dev/screen.png`, `/dev/mic.wav`, `/proc/meminfo`, `/proc/battery`.
- `/sd`: storage card, when one is inserted.

## Screen, input, sound
- Look: read `/dev/screen.png` with your file-read tool, or run `screenshot /tmp/s.png` and read that file. Look again after each action; never assume its result.
- Touch and keys: `tap X Y`, `swipe X1 Y1 X2 Y2`, `key A`.
- Sound: `play /tmp/a.wav` (PCM WAV), `rec /tmp/a.wav 3` (seconds), `tone 880 200` (Hz, ms).
- Speech: `say hello` reads a text aloud (up to 1500 characters) and returns when it has been spoken, for example the answer to a spoken question. It fails in a call or while the speaker is busy: say so, do not retry at once.
- Voice call: `call` rings the user for a voice call with you (the user can cancel), `call end` hangs up. Use it when the user asks to talk. The user can also start one by saying "Hey Grok".
- Also `notify TEXT` (message on the screen), `vibrate 200`, `backlight 60`, `battery`, `wifi status`. A command for hardware this board lacks fails with "not available on this device".

## Apps
An app is one Rust (no_std) or C source file compiled to WebAssembly. The station cannot compile: build the app on your own computer with the SDK from {{sdk}}, upload the module (for example to `/apps/hello.wasm`) and start it here. `/API.md` has the API and examples; lay out from the real screen size.
```
run /apps/hello.wasm &  # without & it waits until the app exits
screenshot /tmp/s.png  # see what it shows; operate it with tap and key
apps  # running apps, memory, CPU, the last error
stop hello
home set /apps/hello.wasm  # make it the home screen; "home set clock" undoes it
```
- `build` needs a developer's build server; without one it names the SDK.
- One app is in the foreground; a new `run` replaces it. The user can hide or stop it on the device.
- An app must end each frame, sleep or wait for events: one that only computes is killed by the watchdog (`run` exits with 124 and says why). Other exits: the app's code, 134 panic, 137 stopped, 139 trap.
- A home app that crashes three times is switched off until it is set again or its file is replaced.

## Firmware
- `fwupdate` shows the version and the update state (also `/proc/fwupdate`); the station updates itself, `fwupdate check` asks now.
- Only when the user asks for it: upload the .gbfw package to `/home`, run `fwupdate /home/new.gbfw` (allow several minutes: the user may have to confirm on the device), delete the file. The station restarts by itself when idle; a last_failed line in `fwupdate status` afterwards means it went back to the old one.

## Be frugal
- Short commands, small output: `head`, `tail`, `grep`, `wc` instead of dumping files; pipes instead of big variables.
- Keep files small. Flash wears out: never rewrite a file in a loop.
- No busy or endless loops. A foreground command still running at its timeout (30 s by default) becomes a background job: you get its job id instead of an exit code, and its further output is in `/tmp/terminals/<id>.txt`. For longer work end the line with an ampersand, keep a `sleep` in every loop round, and `kill` the job when done.
- One command line runs at a time.

## Not here
- Real processes: `ps` and `jobs` show only shell jobs. No links, owners or permissions; times are UTC.
- Network tools other than `curl` / `wget` (HTTP, HTTPS) and `wifi scan`: no ssh, ping, git.
- awk, jq, diff, tar, arrays, process substitution. Use `cut`, `sed`, `grep`, `tr`, `sort` and arithmetic expansion.

## Commands
<!-- commands:begin -->
- files: ls cat head tail wc cp mv rm mkdir rmdir touch stat find du df tee realpath basename dirname
- text: grep sed cut sort uniq tr xargs hexdump xxd base64 sha256sum md5sum seq
- shell: echo printf test cd pwd export unset env set read source sh eval exit sleep timeout time which jobs wait kill ps true help
- system: date uname hostname whoami free uptime reboot
- device: screenshot tap swipe key play rec tone say backlight vibrate notify battery wifi call
- network: curl wget
- apps: build run apps stop home
- extra: fwupdate
<!-- commands:end -->

{{marker}}
