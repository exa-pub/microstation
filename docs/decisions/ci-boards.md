# CI for many boards

## Decision

- **An image counts as working when every one of its boards passes in the emulator**
  (`tests/boards.py`). Usable = the board can show the setup's QR codes, one rule for the lists
  of boards, the releases and the installer (`tools/boarddesc`). `verified = "hardware"` in the
  descriptor says how a board was tested; people see that where they choose one.
- **A pull request builds the images it can affect** (`tools/ci/plan.py`), twice: the release
  files (`ci.yml`), and the bring-up image, which runs as each of its boards (`boards.yml`). A
  board's directory belongs to its image, a UI profile to its images, a driver to the images with
  a board that has its chip; every other input is every image's: at most 7. Nothing if no input of
  the images changed.
- **No sample of the boards:** a run takes seconds, an image minutes. All images take about as
  long as the host tests.
- **An image that does not build stops a version**, candidate or stable, as does a usable board
  that the manifest does not name exactly once (`tools/ci/publish.py`).
- **What the build refuses** (`firmware/build.sh`, so on every pull request): less than 32 KiB free
  in the smallest OTA slot of an image, code beyond the ESP32's instruction flash, a main stack
  under 30,000 bytes.
- **Nothing is reused between builds but the crates' sources**: what ships must not depend on what
  an earlier run left, and a cached dependency build saves little when a job links one image.
- **Once a day** (`daily.yml`), if `main` moved: every image and board, for what merges break
  together. A red run opens an issue with the boards and the commits since the run before. The
  next red one adds to it, a green one closes it.
- **Symbols are function names, without line numbers:** line numbers are 4 MB an image. The code
  depends on the debug setting, so nobody can add them to a release later.

## Smoke test

- It checks the glass and the touch, not only that something is drawn: the bars of a colour test
  picture, a tap's place. It is only as good as m5emu's description of the board: where the two
  disagree, the maker's code or schematic decides ([board-descriptor.md](board-descriptor.md)).
- The P4 runs its C6 with the ESP-Hosted 2.12.3 slave LILYGO publishes.
- m5emu is built from the pinned commit of `tools/ci/m5emu.sh` with the patches beside it, the
  mask ROMs built in; cached by the script's hash. The pin moves when a board needs a newer one.
