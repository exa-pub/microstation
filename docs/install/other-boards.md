# Try another board

For the boards of [the list](../boards.md) without a release. They are tested in the emulator
only: the screen, the sound or the power may be wrong on the real one.

You need the [toolchain](../../CONTRIBUTING.md#toolchain) and the board's id from the list. For the
M5Stack CoreS3 (`cores3`):

```sh
cd firmware
PADDING=no ./build.sh cores3                                  # writes target/cores3.bin
espflash write-bin --chip esp32s3 0x0 target/cores3.bin
```

- `--chip` is the board's chip: `esp32`, `esp32s3` or `esp32p4`.
- This replaces the factory firmware. Save it first if you want it back:
  `espflash read-flash --chip esp32s3 0 <flash size> factory.bin`.
- If the tool cannot connect, hold BOOT while you plug USB in, and run it again.
- The screen leads through WiFi and the sign-in. Later builds go on with the same commands: the
  saved networks and the sign-in stay.
- There are no updates over the air: nothing is published for these boards.

Tell us [how it went](https://github.com/exa-pub/microstation/issues), with the board's id.
