# tests

The host test runner (`host.py`), the m5emu end-to-end suites (`run.sh`, `e2e_*.py`) that
drive the real firmware on a Core2 like a person, the emulator smoke test of every board (`boards.py`:
boot, I2C, first screen, microphone, echo reference; seconds per board, on the images they share), and the ESP32-P4: its
SoC parts and TLS (`soc_p4.py`), its WiFi through the ESP32-C6 and the cloud, once per C6
image (`cloud_p4.py`); an update over the air on any board (`update_board.py`), a clean start
after every kind of reset (`reset_board.py`).

**Not here:** crate tests (each crate's `tests/`), the Waveshare board (`tools/hostsim`).

**Layer:** outside the image.

- Emulator: `M5EMU` points at an m5emu binary. The emulated device reaches the host at the
  docker bridge (`STATION_TEST_HOST`, default `172.17.0.1`); test servers listen there.
- The cloud suites run another board's image with `STATION_BOARD=<id>` (default the Core2
  v1.3): device, console, partitions and co-processor come from its descriptor.
- The stage-3 wake-word test needs the wake-word evaluation set (`$WAKEWORD_DATA/evalset`, see
  [tools/wakeword-train](../tools/wakeword-train/README.md)); it is skipped without it.
- Results go to `tests/evidence/` (never committed).
