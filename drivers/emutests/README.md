# emutests

The driver crates against m5emu's chip models, in-process, without a SoC: a driver's
register writes reach the model, and the test checks what the model then does (paths on,
gains, slots, what a reference input carries).

**Not here:** register sequences checked against the vendor (each driver's own tests).

**Layer:** host tests of `drivers/`. Not run by `tests/host.py`: m5emu is not a cargo
dependency (its repository uses SHA-256 objects), so it needs a checkout:

```sh
git clone <m5emu> .target/m5emu        # from the repository root
cd drivers/emutests && cargo test
```

One file per chip in `tests/`; `src/lib.rs` is the I2C bus over the models.
