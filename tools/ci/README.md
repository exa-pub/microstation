# ci

The images a run builds (`plan.py`), what changes on GitHub (`publish.py`: releases, the rolling
`rc`, the issue of a red daily run) and the m5emu the smoke test runs (`m5emu.sh`, pinned and
patched). Why: [ci-boards.md](../../docs/decisions/ci-boards.md),
[release-channels.md](../../docs/decisions/release-channels.md).

**Not here:** the workflows (`.github/workflows/`), the toolchain pins (`.github/actions/esp`), a
version's files (`firmware/release.sh`).

**Layer:** outside the image. `plan.py`'s `DRIVER_CHIPS` follows `tools/boarddesc`'s chip
names.
