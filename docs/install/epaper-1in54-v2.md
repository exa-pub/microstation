# Install on the Waveshare ESP32-S3-ePaper-1.54 V2

> **Recommended:** install from [flash.microstation.ai](https://flash.microstation.ai) in Chrome or
> Edge. This page covers installing by hand.

## What you need

- The Waveshare ESP32-S3-ePaper-1.54, board revision **V2** (module ESP32-S3-PICO-1-N8R8,
  without touch), and a USB-C data cable.
- A computer with [espflash](https://github.com/esp-rs/espflash) or esptool.
- A 2.4 GHz WiFi network (WPA/WPA2/WPA3-Personal), a phone with a browser, and a Grok account
  with bots.

## Install by hand

Download `epaper-1in54-v2-V-full.bin` (V: the version) from the
[Releases page](https://github.com/exa-pub/microstation/releases), check it against
`checksums.txt` and write it at offset 0:

```sh
espflash write-bin --chip esp32s3 0x0 epaper-1in54-v2-V-full.bin
esptool.py --chip esp32s3 write_flash 0x0 epaper-1in54-v2-V-full.bin
```

If the tool cannot connect, unplug USB, hold **BOOT** (the upper button), plug USB in, release
BOOT and run it again. Then unplug and replug USB to start MicroStation.

The image ends before the partition with the saved networks and the sign-in, so they stay;
`espflash erase-flash` first starts from scratch. The factory firmware is replaced either way;
Waveshare publishes its image if you want it back.

## First start

1. **Buttons card:** it shows what the two buttons do. Press the lower button (PWR) twice
   quickly to go on.
2. **WiFi:** a single press moves through the networks and a double press of the lower button
   selects one. For a network with a password the station shows a QR code: scan it with the
   phone, type the password on the page, press **Play** and hold the phone near the board. See
   [WiFi setup by sound](../decisions/wifi-setup-by-sound.md).
3. **Sign-in:** the station shows a QR code. Open the link on the phone, check that the code
   matches, and confirm. A press shows the code larger.
4. **Skill:** the station offers to add its skill to your bot. You can do this later from
   Settings.

Home shows the clock and "Call Grok". The buttons:
- a single press moves up or down;
- a double press of the upper button goes back, of the lower one selects;
- holding BOOT goes Home, and on Home it records a voice message for the main bot.

## Power

On USB the board is always on. On battery:
- hold PWR to switch it on;
- hold PWR for 3 s and release it to switch it off. The screen keeps the last picture.

Battery operation has not been tested yet.

## Updates

The station checks for a new release every 12 hours; Settings → About shows the version and
"Check now". "Release candidates" there also takes pre-releases
([channels](../decisions/release-channels.md)).

## Troubleshooting

- **The board keeps restarting while a serial monitor is attached:** many monitors reset the
  chip through the USB port. Close the monitor, or use `tools/hw/ws.py`. See
  [development](../development.md#flashing).
- **The screen shows faint traces of earlier pictures:** that is e-paper ghosting. A full
  refresh at the next screen change clears it.
