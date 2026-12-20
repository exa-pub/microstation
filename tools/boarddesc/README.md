# boarddesc

Reads a board's descriptor (`boards/<id>/board.toml`), checks it (pins used once, every name
resolves, one address per device on a bus) and writes Rust: the `BoardCaps` and, for the
firmware, the pins, addresses, power-up sequence and the cfg flags that pick drivers and the
UI profile. The format: [board-descriptor.md](../../docs/decisions/board-descriptor.md).

**Not here:** the board runtime that uses the constants (`firmware/src/assemble`).

**Layer:** host tools; a build-dependency of `firmware` and `stationsim`.
