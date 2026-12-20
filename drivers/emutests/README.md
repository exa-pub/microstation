# emutests

The driver crates against m5emu's chip models, in-process over a virtual I2C bus, without a SoC:
what a driver writes must put the model into the state the datasheet promises. One file per chip
in `tests/`.

**Not here:** the drivers' own unit tests (mock buses, in each crate, run by `tests/host.py`);
board wiring (rails gating parts, resets) and timing, which are board-level tests.

**Layer:** tests only; not run by `tests/host.py`, as m5emu cannot be a cargo dependency.

**Run:** clone m5emu to `.target/m5emu` (in a worktree, link it to `.target/m5emu` there), then
`cd drivers/emutests && cargo test`.
