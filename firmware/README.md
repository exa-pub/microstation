# firmware

The esp-hal backend: implements `station::platform` on each board, runs the radio, network and
TLS, and starts the station's tasks on two cores.

**Not here:** product logic (`crates/station` and below), chip drivers (`drivers/`), what a
board is (`boards/<id>/board.toml`).

**Layer:** board runtime and the binary. One crate, one feature per chip: `build.rs` turns the
descriptors of an [image](../docs/decisions/shared-images.md)'s boards into a table and cfg flags,
`src/assemble` picks the board by its id on the flash and builds it.
Uses `netrun`, `esphost` (the P4's WiFi), the vendored crates, the drivers and the portable
crates.

**Bench tooling** (feature `bringup`, never shipped) is apart from the production code:
`src/bench/` holds the bench console's commands and sits on top (only `main` uses it);
`src/probe/` holds the instruments that board and platform code feed, each call behind
`#[cfg(feature = "bringup")]`, and uses nothing above `mem`.

**The radio** is a feature: `wifi-radio` (esp-radio, the ESP32 and S3) or `wifi-hosted`
(`esphost`: the ESP32-P4's ESP32-C6, [esp-hosted.md](../docs/decisions/esp-hosted.md)). The
WiFi policy (`src/net/wifi.rs`) is the same on both.

**No module cycles** below `main` and `bench`: `assemble` uses `fb`, `mem`, `probe` and
`mk_static!`; `platform`, `net` and the panic handler may use it, never the other way round.

Build, flash and test: [CONTRIBUTING.md](../CONTRIBUTING.md),
[development](../docs/development.md).
