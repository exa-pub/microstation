# ci

The CI's board plan (`plan.py`: the boards with release files, the images a change needs,
shards), a job's images (`boards.sh`: links, release files, the compile check of every board),
what changes on GitHub (`publish.py`: releases, the rolling `rc`, pruning, the issue of a red
daily run) and the m5emu the smoke test runs (`m5emu.sh`, pinned and patched). Why:
[ci-boards.md](../../docs/decisions/ci-boards.md),
[release-channels.md](../../docs/decisions/release-channels.md).

**Not here:** the workflows (`.github/workflows/`), the toolchain pins (`.github/actions/esp`).

**Layer:** outside the image. `plan.py`'s `DRIVER_CHIPS` follows `tools/boarddesc`'s chip
names.
