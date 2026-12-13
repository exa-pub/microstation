# Install on the Waveshare ESP32-S3-ePaper-1.54 V2

## What you need

- The Waveshare ESP32-S3-ePaper-1.54, board revision **V2** (module ESP32-S3-PICO-1-N8R8,
  without touch), and a USB-C data cable.
- A computer with [espflash](https://github.com/esp-rs/espflash) (`cargo install espflash`) or
  Espressif's `esptool`.
- A 2.4 GHz WiFi network (WPA/WPA2/WPA3-Personal), a phone with a browser, and a Grok account
  with bots.

## Get the image

Download `epaper-1in54-v2-V-full.bin` (V: the version) from the latest release on the
[Releases page](https://github.com/exa-pub/microstation/releases) and check it against
`checksums.txt`. It is a merged image: the bootloader, the partition table and the application.

## Flash it

The USB-C socket is the chip's own USB port, and the flashing tools reset the chip into its
download mode through it:

```sh
espflash write-bin --chip esp32s3 0x0 epaper-1in54-v2-V-full.bin
# or
esptool.py --chip esp32s3 write_flash 0x0 epaper-1in54-v2-V-full.bin
```

If the tool cannot connect, enter the download mode by hand. Unplug USB, hold **BOOT** (the
upper button), plug USB in, release BOOT, and run the command again. When the write is done,
unplug and replug USB to start MicroStation.

Writing the image replaces the factory firmware; Waveshare publishes its factory image if you
want it back. The image ends where the application ends: saved WiFi networks, the sign-in and
the files lie beyond it and survive a later full-image flash. To start from scratch, erase the
flash first (`espflash erase-flash`).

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
