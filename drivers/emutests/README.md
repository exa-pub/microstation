# emutests

The drivers in `drivers/` against m5emu's chip models, in-process: a virtual I2C bus puts a
model behind the `embedded-hal-async` traits, without a SoC. One file per chip in `tests/`.

**Not here:** the drivers' own unit tests (mock buses, in each crate, run by `tests/host.py`).

**Run:** clone m5emu to `.target/m5emu` at the repository's root, then `cargo test` here.
m5emu is a path dependency because it cannot be a git one; `tests/host.py` does not run this.

**Layer:** drivers, host only.
