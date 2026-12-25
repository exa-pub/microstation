# Contributing to MicroStation

Start with [docs/architecture.md](docs/architecture.md) and
[docs/decisions/](docs/decisions/README.md); testing, flashing and releases are in
[docs/development.md](docs/development.md).

![MicroStation architecture: layers and module dependencies](docs/media/architecture.png)

## Toolchain

- **Xtensa Rust** via [espup](https://github.com/esp-rs/espup); `. ~/export-esp.sh` before
  building firmware. The P4 also needs Espressif's RISC-V GCC (`riscv32-esp-elf`, the
  crosstool-NG release pinned in `.github/actions/esp`) on the `PATH`: MbedTLS's C. `firmware/rust-toolchain.toml` pins rustc 1.97
  ([why](docs/decisions/esp-hal-pinned.md)).
- **espflash** 4.x; **cmake** and **ninja** (MbedTLS is built from source).
- **Stable Rust** for host crates and tools, **python3** for tests, **node** for `web/wifi` and `web/flash` (whose tests also need Chrome or Chromium).

## Build

```sh
cd firmware
./build.sh [BOARD]        # target/BOARD.bin (merged) and target/BOARD.app.bin
./flash.sh BOARD [PORT]   # ... and onto the board; its WiFi and sign-in stay
./check.sh [IMAGE...]     # every image compiles (production and bring-up)
./size.sh [IMAGE]         # flash and RAM budget
```

`BOARD` is a [board id](docs/architecture.md#boards), a directory under `boards/`:
`core2-v13` (the default), `epaper-1in54-v2`, ... It is built as the image it shares with other
boards (`firmware/images.txt`, [why](docs/decisions/shared-images.md)). `python3 tests/boards.py
BOARD` runs the bring-up image in m5emu (boot, I2C, first screen, microphone, echo reference).

## Test

```sh
python3 tests/host.py            # host tests (quick tier) and the docs check: before every commit
python3 tests/host.py all        # also the slow suites
cd crates/<name> && cargo test   # one crate
tests/run.sh [cloud|stage3|stage4|update]   # m5emu end-to-end: once per release cut
```

## Principles

- **Layers point down.** Product logic in portable `no_std` crates; hardware behind the
  `station::platform` traits; board differences through `BoardCaps`, never board checks.
- **One responsibility per crate.** A crate's README says it in one or two sentences.
- **Host tests first:** crate tests, then `tools/hostsim`, then the emulator, then boards.
- **Memory:** large buffers in PSRAM; a PSRAM object belongs to one core.
- **Simplest change that solves the problem;** fix causes, don't add retries.
- **No secrets** in logs, commits or test output.
- **Vendored crates** change only with a regenerated patch and a line in
  [vendored-crates.md](docs/decisions/vendored-crates.md).
- **Docs say what the code cannot:** principles, decisions and their reasons, install steps.
  No API tours or file maps; state what is true now, without history. Cut every sentence that
  is not useful. `tools/doccheck.py` checks links and language and lists unusually long files.
- **Commits:** one logical change each, subject prefixed with the area (`grokvoice: …`).

## Licence

Contributions are released under the project's licence ([LICENSE](LICENSE)); third-party
material is listed in [THIRD_PARTY.md](THIRD_PARTY.md).
