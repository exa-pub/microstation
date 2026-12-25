# Install on another board

For the boards of [the catalog](../catalog.md) tested in the emulator: the screen, the sound or the
power may be wrong on the real one.

1. Open [flash.microstation.ai](https://flash.microstation.ai) in Chrome or Edge on a computer.
2. Plug the board in by USB and choose **Connect**. If it does not connect, hold BOOT while you
   plug it in, release it, and choose **Connect without reset** from the menu beside the button.
3. Choose your board. Many boards have the same chip and memory, and the page cannot tell them
   apart: with another board chosen the station does not start. Then install again for the right
   one. Versions before 0.6.0 do not update themselves: take a newer one, if need be a candidate
   (**Show release candidates**).
4. Choose **Install**. The screen then leads through WiFi and the sign-in.

Updates come over the air. If you installed a candidate newer than the stable release, switch
**Release candidates** on in Settings, About, to get the next one.

Coming from a version before 0.6.0, install from the page once more. WiFi and sign-in stay, but
on boards with 8 MB of flash, whose memory is laid out anew.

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
./flash.sh cores3 /dev/ttyACM0
```

Later builds go on the same way: the saved networks and the sign-in stay. A build of your own does
not look for updates.
