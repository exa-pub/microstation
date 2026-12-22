# Install on another board

For the boards of [the catalog](../catalog.md) tested in the emulator: the screen, the sound or the
power may be wrong on the real one.

1. Open [flash.microstation.ai](https://flash.microstation.ai) in Chrome or Edge on a computer.
2. Plug the board in by USB and choose **Connect**. If it does not connect, hold BOOT while you
   plug it in, release it, and choose **Connect without reset** from the menu beside the button.
3. Choose your board. Many boards have the same chip and memory, and the page cannot tell them
   apart: the image of another board does not work. If yours is not in the stable release yet,
   tick **Show release candidates**.
4. Choose **Install**. The screen then leads through WiFi and the sign-in.

Updates come over the air. A board that was in no stable release when you installed it needs
**Release candidates** on, in Settings, About.

This replaces the factory firmware. Save it first if you want it back (`--chip` is `esp32`,
`esp32s3` or `esp32p4`):

```sh
espflash read-flash --chip esp32s3 0 <flash size> factory.bin
```

Tell us [how it went](https://github.com/exa-pub/microstation/issues), with the board's id.

## Build it yourself

You need the [toolchain](../../CONTRIBUTING.md#toolchain) and the board's id from the catalog, here
the M5Stack CoreS3's:

```sh
cd firmware
PADDING=no ./build.sh cores3                                  # writes target/cores3.bin
espflash write-bin --chip esp32s3 0x0 target/cores3.bin
```

Later builds go on the same way: the saved networks and the sign-in stay. A build of your own does
not look for updates.
