# Install on the M5Stack Core2 v1.3

## What you need

- An M5Stack Core2 **v1.3** (with the AXP192 power chip; v1.1 has another one and does not
  run this firmware) and a USB-C data cable.
- A computer with [espflash](https://github.com/esp-rs/espflash) (`cargo install espflash`) or
  Espressif's `esptool`.
- A 2.4 GHz WiFi network (WPA/WPA2/WPA3-Personal), a phone with a browser, and a Grok account
  with bots.

## Get the image

Download `core2-v13-V-full.bin` (V: the version) from the latest release on the
[Releases page](https://github.com/exa-pub/microstation/releases) and check it against
`checksums.txt`. It is a merged image: the bootloader, the partition table and the application.

## Flash it

Connect the Core2 by USB and write the image at offset 0:

```sh
espflash write-bin 0x0 core2-v13-V-full.bin
# or
esptool.py --chip esp32 write_flash 0x0 core2-v13-V-full.bin
```

Add `-p <port>` (espflash) or `--port <port>` (esptool) if more than one serial port is
present. The tools reset the board into its download mode by themselves. The board restarts
into MicroStation when the write is done.

The image ends where the application ends: saved WiFi networks, the sign-in and the files lie
beyond it and survive a later full-image flash. To start from scratch, erase the flash first
(`espflash erase-flash`).

## First start

1. **WiFi:** the station scans and lists the networks. Tap yours. For a network with a password
   the station shows a QR code: scan it with the phone, type the password on the page that
   opens, press **Play** and hold the phone near the station. The station hears the password,
   joins and saves the network. See [WiFi setup by sound](../decisions/wifi-setup-by-sound.md).
2. **Sign-in:** the station shows a QR code and a code. Open the link on the phone, check that
   the code matches, and confirm. Nothing is typed on the device.
3. **Skill:** the station offers to add its skill to your bot, so the bot knows the device.
   You can do this later from Settings.

Then Home shows the clock. The keys below the screen are shortcuts: A opens your bots, B the
main bot's chat, and C Settings.

## Power

The power button on the left side switches the board on with a short press and off with a
4 s hold. The AXP192 power chip handles it in hardware.

## Updates

The station checks the latest GitHub release every 12 hours; Settings → About shows the version and
"Check now". Updates install into the second app slot and roll back by themselves if the new
firmware does not start. "Release candidates" there also takes pre-releases
([channels](../decisions/release-channels.md)).

## Troubleshooting

- **Nothing happens after the flash:** press the reset button on the bottom of the board, or
  unplug and replug USB.
- **The station does not hear the password:** turn the phone's volume up and hold it closer.
  In a noisy room, use the page's "classic sound" link.
- **Developers:** flash only the app slot and keep the saved settings. See
  [development](../development.md#flashing).
