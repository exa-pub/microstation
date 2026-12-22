# CI for many boards

## Decision

- **Every usable board gets release files:** a board that passes in the emulator counts as
  working. Usable = it can show the setup's QR codes, one rule for the lists of boards, the
  release files and the installer (`tools/boarddesc`). `verified = "hardware"` in the
  descriptor says how a board was tested; people see that where they choose one.
- **A stable release is complete.** One usable board that does not build stops the promote,
  which names it.
- **A candidate waits for the tests and the boards tested on hardware only** (`ci.yml`). The
  others get their files into some candidates ([channels](release-channels.md)); a board that
  does not build is left out there and turns that run red.
- **Release files are built from the sources**, never from the cached dependency build below:
  what ships must not depend on what an earlier run left. It costs little, because a job of
  `board-files.yml` compiles the dependencies once and links a dozen boards. The promote and
  the candidates use that same workflow, so only the version differs.
- **Symbols of the emulator-tested boards are function names, without line numbers:** full debug
  information is 13 MB per board compressed, for all of them about the 2 GB GitHub takes in one
  file. An image is the same only with the same debug setting, so all of them build that way.
- **Which boards run** (`tools/ci/plan.py`):
  - pull request: the boards the change touches (their directory, a driver they use, or
    every board for shared code) and the representatives, with the m5emu smoke test;
  - push to main: every board; nightly: every board with the smoke test.
- **A board lives in `boards/<id>/` and its feature line only.** Shared code and tools take
  its facts from the descriptor (fwpack its chip, by `release.sh`), so a board's pull request
  runs that board and the representatives.
- **Representatives:** one per SoC, audio topology and display class: Core2 v1.3 and v1.1,
  e-paper, BOX-3, Touch-LCD-1.83, MagiClick 2.5 (compact), Touch-LCD-1.85C (round, QSPI),
  SenseCAP Watcher (knob), Bread Compact S3 LCD (I2S microphone and amplifier), T-Circle-S3
  V1.1 (PDM microphone), Yunliao S3 (ES8388), Bread Compact S3 OLED 128×64 (oled), CoreS3
  (AW88298 and ES7210), ESP32-S3-LCD-EV-Board (RGB panel), ATK-DNESP32S3-BOX (i80 panel), P4X
  Function-EV (ESP32-P4, the C6 co-processor). A new UI profile, audio topology, display bus or
  SoC adds its pilot.
- **Per board:** a production link (with the OTA slot check) and a bring-up link. The P4's
  smoke test runs its C6 with the ESP-Hosted 2.12.3 slave LILYGO publishes.

## Cached dependency build

- The crates an image links do not depend on the board: its feature changes only
  `station-fw`. One build per SoC and kind (production, bring-up) is cached,
  `fwdeps-<soc>-<kind>-…`, saved by main and nightly, restored by every shard.
- Checkout dates every file now, so cargo would rebuild every path crate. The cache stores
  the blob list it was built from; files unchanged since get an old date, so cargo recompiles
  only what changed. What cargo does not track (its configuration, the toolchain, MbedTLS's C
  settings) is in the key's prefix: a change there starts from nothing.
- No debug information in these builds: smaller caches.
- A shard links four images at once (fat LTO is one thread), each in its own copy of the
  build: cargo locks a target directory.

## m5emu

- Built in CI from the pinned commit of `tools/ci/m5emu.sh` with the patches beside it,
  the mask ROMs built in; cached by the script's hash. The pin moves when a board needs a
  newer m5emu.
