# CI for many boards

## Decision

- **Every usable board gets release files:** a board that passes in the emulator counts as
  working. Usable = it can show the setup's QR codes, one rule for the lists of boards, the
  release files and the installer (`tools/boarddesc`). `verified = "hardware"` in the
  descriptor says how a board was tested; people see that where they choose one.
- **A stable release is complete.** One usable board that does not build stops the promote,
  which names it.
- **A candidate waits for the tests and the boards tested on hardware only** (`ci.yml`). The
  others get their files into one candidate a day ([channels](release-channels.md)); a board
  that does not build is left out there and turns that run red.
- **Release files are built from the sources**, never from the cached dependency build below:
  what ships must not depend on what an earlier run left. It costs little, because a job of
  `board-files.yml` compiles the dependencies once and links a dozen boards. The promote and
  the daily run use that same workflow, so only the version differs.
- **Symbols of the emulator-tested boards are function names, without line numbers:** full debug
  information is 13 MB per board compressed, for all of them about the 2 GB GitHub takes in one
  file. An image is the same only with the same debug setting, so all of them build that way.
- **What is built when** (`tools/ci/plan.py`):
  - pull request: the bring-up images of the representatives and of the boards that use a
    changed driver, with the m5emu smoke test; both images of the boards whose directory or
    feature changed; the production images with the least room in their OTA slot. Every board
    compiles, in both configurations. Nothing if no input of the images changed. A driver of
    more than 40 boards, or an edit of more than 40, counts as shared code: the
    representatives stand for them;
  - push to main: only the boards tested on hardware, for the candidate;
  - once a day, if there is a new candidate (`daily.yml`): every board. The release files are
    the production images; the bring-up images get the smoke test, which the files do not
    wait for;
  - "Run workflow" of Boards on a branch, for a risky change: both images of every board, with
    the smoke test.
- **Found only by the daily run,** for a board whose image the pull request did not link: too
  little room for the code, the main stack or the OTA slot; a missing symbol; whatever the
  smoke test sees.
- **A red daily run opens an issue** with the boards and the commits since the run before.
  The next red one adds to it, a green one closes it.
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
- **The P4's smoke test** runs its C6 with the ESP-Hosted 2.12.3 slave LILYGO publishes.

- **The smoke test checks the glass and the touch**, not only that something is drawn: the bars
  of a colour test picture, a tap's place. It is only as good as m5emu's description of the
  board: where the two disagree, the maker's code or schematic decides
  ([board-descriptor.md](board-descriptor.md)).

## Cached dependency build

- The crates an image links do not depend on the board: its feature changes only
  `station-fw`. The bring-up images' build is cached per SoC, `fwdeps-<soc>-bringup-…`, saved
  by the daily run, restored by every shard. Production images build from the sources.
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
