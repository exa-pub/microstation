# Own WiFi receive ring (ESP32 only)

## Decision

On the ESP32 the MAC's receive descriptor ring belongs to the station
(`firmware/vendor/esp-radio/src/wifi/ownrx.rs`):

- data frames from the access point go to the network task as pointers into the ring:
  no allocation, no copy, no second event per frame;
- block-ack reordering and the CCMP replay check are done there;
- everything else (management, EAPOL, broadcast) goes back to the library.

## How it replaces the library's ring

- `blobpatch.rs` extracts two objects of `esp-wifi-sys-esp32` 0.3.0 at build time, weakens four
  functions and renames one symbol; no library code is in the repository.
- The sizes of the patched functions are checked: another library version fails the build
  instead of misbehaving.

## Sizes

- 16 descriptors of 1600 B, one block of internal RAM (25.6 kB, fixed).
- 16 was as fast as 24 and leaves more idle heap than the library's 10.
- A frame is copied to the internal heap only when the MAC runs short of descriptors, and
  only while 16 kB of heap stay free; otherwise it is dropped and TCP repairs it.

## The ESP32-S3

The ring is written for the ESP32's MAC, its registers and the ESP32 library's objects. The
S3 board therefore uses the library's own receive path (feature `blob-rx`, set by
`chip-esp32s3`); everything above the radio's queue is the same.

## Consequences

- About 16 % less of core 0 in the radio path at the same rate.
- Tied to one library version.
- The ring costs its 25.6 kB of internal RAM even when idle.
