# Working in this repository

MicroStation: `no_std` Rust firmware for the M5Stack Core2 (ESP32) and the Waveshare
ESP32-S3-ePaper-1.54. Read [docs/architecture.md](docs/architecture.md) and
[docs/decisions/](docs/decisions/README.md) before changing structure, networking, TLS,
audio rates, updates or vendored crates.

## Checks

- `python3 tests/host.py` before every commit (host tests and `tools/doccheck.py`).
- `cd crates/<name> && cargo test` for one crate; `cd firmware && ./check.sh` for both boards.
- Slow suites (`tests/host.py all`, `tests/run.sh`) once per release cut. hostsim before the
  emulator; a single emulator test only for a device-only problem.

## Safety rules

- Never print WiFi passwords, tokens, sign-in codes or cookies: not in logs, commits, test
  output or messages. Read them from files; mask them in reports.
- Flash the app slot only (`espflash flash --erase-parts otadata`, `firmware/flash-ws.sh`).
  Never erase `kv`, `nvs` or `storage`: they hold the user's WiFi and sign-in.
- Waveshare consoles only through `tools/hw/ws.py run|send|reset`; other monitors reset the
  board into a download-mode loop.
- Kill only processes you started, by PID. No `pkill`, no `killall`.
- Keep scratch notes outside the repository; never commit them or `tests/evidence/`; never
  `git add -f`.
- Builds with `bringup`, `prof` or `console-probe` never ship; `prof` is for the emulator only.

## Code rules

- Dependencies point down the layers; no board checks in shared crates, use `BoardCaps`.
- A PSRAM object belongs to one core; atomics shared between cores live in internal RAM.
- Vendored crates (`firmware/vendor/`) change only with `./diff.sh` and a line in
  `docs/decisions/vendored-crates.md`.
- Don't add workarounds for a technical limit (retries, redials) without asking: fix the cause.
- Don't change product behaviour or the call audio rates (16 kHz up, 24 kHz down) without asking.
- No backward-compatibility shims for unreleased formats. No over-engineering.

## Docs rules

- Docs hold what the code cannot show: principles, rules, non-obvious decisions and why,
  install steps, features. Anything derivable from code (APIs, file maps, internals) stays out.
- For every sentence ask whether it is useful; cut what is not. Usual sizes: a module README
  a few lines (responsibility, boundaries, layer), a decision about 1,000–2,500 characters,
  other docs up to about 3,000. Short lines and lists, not dense prose.
- One topic per file; don't repeat a fact in another file, link to it.
- New decisions go to `docs/decisions/`. State what is true now: no history, branch names or
  measurement logs; numbers only with their conditions. English only.
