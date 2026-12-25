# Architecture

`no_std` Rust on esp-hal, without ESP-IDF. Product logic lives in portable crates tested on
the host; `firmware/` adapts them to a chip and a board.

## Layers

From the bottom up; a crate depends only on crates in rows above its own.

| Layer | Crates |
| --- | --- |
| SoC | `firmware/vendor` (esp-hal, the radio), `firmware/esphost` (the ESP32-P4's WiFi co-processor), `firmware/netrun` |
| Chip drivers | `drivers/<function>/<chip>`: one crate per chip family, over `embedded-hal`, no board knowledge |
| Protocols and engines | `nettcp`, `esphosted`, `tlsrec`, `chachapoly`, `audiokit`, `wakeword`, `sonic`, `grokpb`, `grokclient`, `grokvoice`, `callaudio` (a call's audio from the microphone to the session), `vfs`, `shell`, `apprt`, `fwupdate`, `tracehook` |
| UI contract and toolkit | `uikit` (drawing, shared components), `uimodel` (routes, models, actions, `Frontend`), `uifocus` (the state machine and widgets of the focus-driven profiles) |
| UI profiles | `ui/touch-rect`, `ui/epaper`, `ui/compact`, `ui/round`, `ui/oled`: screens for a class of screen and input |
| Features | `convo` (bots, chats, dictation, calls), `appsvc` (apps) |
| Product core | `station`: the tasks, the flows, the `platform` traits, the `BoardCaps` type; wires the rows above but the UI profiles |
| Boards | `boards/<id>/board.toml` (data), `quirks.rs` where data cannot say it |
| Board runtime | `firmware` (`src/assemble`: the board built from its descriptor; the binary) |
| Host only | `stationsim` (the station with a mock platform, every board's caps and every UI profile, in virtual time), `tools/boarddesc` (reads descriptors) |

The contract and the toolkit are shared; a UI profile assembles screens from them for one
class of screen and input. The firmware picks the profile from the board's screen and input
class at compile time (`Platform::Frontend`), or the board names it
([profiles](decisions/ui-profiles.md)). `station` speaks only the contract.

`firmware` sits at both ends: it implements `station::platform` on the hardware and starts
`station`'s tasks. Host tools (`tools/`) and the SDK (`sdk/`) are outside the image.

## Boards

Each board has one id, `BoardCaps.id`: the model and its hardware revision, `core2-v13`
(M5Stack Core2 v1.3) and `epaper-1in54-v2` (Waveshare ESP32-S3-ePaper-1.54 V2);
the others are in [catalog.md](catalog.md). A later revision that needs other code gets its own
id. The id names everything of the board: the cargo feature `board-<id>`, the directory
`boards/<id>/`, the build argument, the update packages and release files, and what apps see.
People read the board's name (`BoardCaps.name`).

A board is data: its descriptor ([format](decisions/board-descriptor.md)) becomes Rust
constants and cfg flags at build time, and `firmware/src/assemble` builds buses, drivers and
the power-up from them with static dispatch. One image per board; one for all boards of a chip
and a UI is in the works ([shared-images.md](decisions/shared-images.md)).

## Principles

- **Portable by default.** `crates/*` and `ui/*` are `#![no_std]` + `alloc`, async
  without `Send` bounds, with no esp dependency. A crate defines the traits it needs; `station` adapts between them.
- **No board checks in shared code.** Everything a board differs in is a `BoardCaps` field
  (screen, input, audio duplex and rates, memory, peripherals).
- **Drivers know no board.** Pins, addresses and levels come from the caller; a driver works
  over `embedded-hal` traits and is tested on the host against mock buses.
- **Frontends are pure state machines.** No I/O, no timers. The backend sends `Go(Route)` and
  `Model` updates; the frontend answers with `Action`s (`uimodel`).
- **Two cores, three tasks.** The PRO core runs the radio, the network and the app task
  (WiFi, sign-in, chats, calls, apps, updates). The APP core runs the UI, input, audio and a
  call's TLS reader. A TLS handshake or a flash write never stalls the screen. Tasks talk
  through bounded channels.
- **Memory.** Internal RAM only for DMA, stacks, interrupt paths and data shared across cores;
  anything of 256 B or more goes to PSRAM; read-only data stays in flash.
- **A PSRAM object belongs to one core.** On the ESP32 a compare-and-set in PSRAM is not
  atomic between cores. Counts, locks and wakers shared across cores live in internal RAM
  (listed in `crates/station/src/crosscore.rs`).
- **Host tests first.** Every crate has host tests; `tools/hostsim` runs the whole station in
  virtual time; the emulator and boards come last.
- **No Cargo workspace.** Each crate and tool has its own `Cargo.lock`. The firmware is one
  crate with one feature per board, because per-package profiles and `[patch]` apply only at
  a workspace root.

Why the network, TLS, update and runtime look the way they do: [decisions/](decisions/README.md).
