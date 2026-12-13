# Install on the M5Stack Core2 v1.3

## What you need

- An M5Stack Core2 **v1.3** (with the AXP192 power chip; v1.1 has another one and does not
  run this firmware) and a USB-C data cable.
- A computer with Chrome or Edge.
- A 2.4 GHz WiFi network (WPA/WPA2/WPA3-Personal), a phone with a browser, and a Grok account
  with bots.

## Install

1. Open [flash.microstation.ai](https://flash.microstation.ai) in Chrome or Edge on the computer.
2. Plug the Core2 in, choose **Connect** and pick the *USB Single Serial* port. The page
   recognises the board by its chip.
3. Keep the latest version and **Keep WiFi and sign-in**, then choose **Install**. The page checks
   the image against the release's `checksums.txt`, writes it and restarts the board.

The image ends before the partition with the saved networks and the sign-in, so they stay.
**Erase everything first** starts from scratch.

### By hand

Download `core2-v13-V-full.bin` (V: the version) from the
[Releases page](https://github.com/exa-pub/microstation/releases), check it against
`checksums.txt` and write it at offset 0 with [espflash](https://github.com/esp-rs/espflash) or
esptool:

```sh
espflash write-bin 0x0 core2-v13-V-full.bin
esptool.py --chip esp32 write_flash 0x0 core2-v13-V-full.bin
```

Add `-p <port>` (espflash) or `--port <port>` (esptool) if more than one serial port is
present; `espflash erase-flash` before it starts from scratch.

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

- **Nothing happens after the install:** press the reset button on the bottom of the board, or
  unplug and replug USB.
- **The station does not hear the password:** turn the phone's volume up and hold it closer.
  In a noisy room, use the page's "classic sound" link.
- **Developers:** flash only the app slot and keep the saved settings. See
  [development](../development.md#flashing).
