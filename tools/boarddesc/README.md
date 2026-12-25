# boarddesc

Reads a board's descriptor (`boards/<id>/board.toml`), checks it (pins used once, every name
resolves, one address per device on a bus) and writes Rust: the `BoardCaps` and, for a
firmware image, the pins, addresses and power-up sequences of its boards and the cfg flags that
pick drivers and UI profiles. The format: [board-descriptor.md](../../docs/decisions/board-descriptor.md).

`cargo run --example list` writes the catalog of boards for people, [docs/catalog.md](../../docs/catalog.md),
and their number in the README; a test fails when they are out of date.

`cargo run --example web` writes the installer's boards, `web/flash/public/js/board-data.js`: the
usable ones, each with its image.

`cargo run --example image -- NAME` prints an image's boards; with `build` what the firmware's scripts
need of an image or a board.

`m5emu.py` holds the wiring half to m5emu's: `import DEVICE` drafts a descriptor from
`m5emu --wiring`, `verify ID...` compares one with it (`tests/boards.py` runs it).

`board_id.py ID IMAGE` writes a board's id into a merged image
([shared-images.md](../../docs/decisions/shared-images.md)).

**Not here:** the board runtime that uses the constants (`firmware/src/assemble`).

**Layer:** host tools; a build-dependency of `firmware` and `stationsim`. m5emu is not a
dependency: only `m5emu.py` calls it.
