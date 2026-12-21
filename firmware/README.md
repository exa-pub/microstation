# firmware

The esp-hal backend: implements `station::platform` on each board, runs the radio, network and
TLS, and starts the station's tasks on two cores.

**Not here:** product logic (`crates/station` and below), chip drivers (`drivers/`), what a
board is (`boards/<id>/board.toml`).

**Layer:** board runtime and the binary. One crate, one feature per board: `build.rs` turns the
board's descriptor into constants and cfg flags, `src/assemble` builds the board from them.
Uses `netrun`, the vendored crates, the drivers and the portable crates.

**Bench tooling** (feature `bringup`, never shipped) is apart from the production code:
`src/bench/` holds the bench console's commands and sits on top (only `main` uses it);
`src/probe/` holds the instruments that board and platform code feed, each call behind
`#[cfg(feature = "bringup")]`, and uses nothing above `mem`.

**A chip without the station's radio** (the ESP32-P4, whose WiFi is a co-processor) builds
`station-bare` (`src/bare/`, feature `bare`): the station's core offline with the station
binary's SoC parts (`mem`, `platform`, the console, the panic handler, the watchdog, by path),
and its TLS measured and proven on the console (`src/bare/crypto.rs`). It is the first image on
a new chip and never ships ([esp32p4.md](../docs/decisions/esp32p4.md)).

**No module cycles** below `main` and `bench`: `assemble` uses `fb`, `mem`, `probe` and
`mk_static!`; `platform`, `net` and the panic handler may use it, never the other way round.

Build, flash and test: [CONTRIBUTING.md](../CONTRIBUTING.md),
[development](../docs/development.md).
