# firmware

The esp-hal backend: implements `station::platform` on each board, runs the radio, network and
TLS, and starts the station's tasks on two cores.

**Not here:** product logic (`crates/station` and below). Drivers that need no HAL live in
their own crate (`epaper-1in54-v2-bsp`).

**Layer:** chip and board, and the binary. One crate, one feature per board. Uses `netrun`, the
vendored crates and the portable crates.

**Bench tooling** (feature `bringup`, never shipped) is apart from the production code:
`src/bench/` holds the bench console's commands and sits on top (only `main` uses it);
`src/probe/` holds the instruments that board and platform code feed, each call behind
`#[cfg(feature = "bringup")]`, and uses nothing above `mem`.

**No module cycles** below `main` and `bench`: boards use `fb`, `mem`, `probe` and `mk_static!`;
`platform`, `net` and the panic handler may use the board, never the other way round.

Build, flash and test: [CONTRIBUTING.md](../CONTRIBUTING.md),
[development](../docs/development.md).
