# tests

The host test runner (`host.py`) and the m5emu end-to-end suites (`run.sh`, `e2e_*.py`) that
drive the real Core2 image like a person.

**Not here:** crate tests (each crate's `tests/`), the Waveshare board (`tools/hostsim`).

**Layer:** outside the image.

- Emulator: `M5EMU` points at an m5emu binary. The emulated device reaches the host at the
  docker bridge (`STATION_TEST_HOST`, default `172.17.0.1`); test servers listen there.
- The stage-3 wake-word test needs the wake-word evaluation set (`$WAKEWORD_DATA/evalset`, see
  [tools/wakeword-train](../tools/wakeword-train/README.md)); it is skipped without it.
- Results go to `tests/evidence/` (never committed).
