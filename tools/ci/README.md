# ci

The CI's board plan (`plan.py`: release boards, the boards a change touches, shards), a
shard's links on the cached dependency build (`boards.sh`) and the m5emu the smoke test runs
(`m5emu.sh`, pinned and patched). Why: [ci-boards.md](../../docs/decisions/ci-boards.md).

**Not here:** the workflows (`.github/workflows/`), the toolchain pins (`.github/actions/esp`).

**Layer:** outside the image. `plan.py`'s `DRIVER_CHIPS` follows `tools/boarddesc`'s chip
names.
