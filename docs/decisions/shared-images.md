# Shared images: one for all boards of a chip and a UI

## Decision

- **An image is named by its boards' chip and UI profile** (`s3-compact`; several UIs with `+`,
  all of a chip's with its name alone), and holds the boards the descriptors put there. `./build.sh s3-compact` builds one;
  `tests/boards.py --image s3-compact` runs it as each of its boards.
- **The image carries its boards' descriptions,** written by `boarddesc` from the same
  `board.toml` files: a corrected description arrives with an update. They are constants of one
  Rust type (`assemble/table.rs`), not a format of our own: no parser, no versions, and the
  compiler checks them.
- **The flash holds only the board's id,** at 0x12000, in a sector no partition table of ours
  uses (`fwupdate::board`). Updates write slots and the station's reset erases `kv`; only the
  installer writes there.
- **Without a board of its own the image drives no pin:** no id, an unknown one, one of another
  image, or a PSRAM in the chip that is not the board's. It says so on both console ports. As an
  update on trial it goes back to the previous firmware at once.
- **A board released before there were ids has none** and takes its shared image over the air
  (`[station] without_id`). The image takes a flash without an id for that board only if something
  tells it from the image's others. (Its sector may hold what the maker's firmware left there:
  only a record with its CRC is an id.)
  - `s3-epaper`: the flash's size, the ePaper-1.54's 8 MB. On the others, all with 16 MB, its
    pins would drive against a panel's BUSY, an ADC's data or a key.
  - `esp32-touch-rect`, for the Core2 v1.3: the power chip. The v1.1's AXP2101 answers at the
    address of the others' AXP192, whose power-up would set its rails wrong, the ESP32's own
    supply among them. So the image reads the chip's identity register before it writes, as
    M5Stack's libraries do, and takes its board with that chip, whatever the id says; a chip it
    does not know gets no power-up. (A v1.0 without an id runs as a v1.3: the same parts.)
- **One source for both kinds of image.** Each choice is an enum with the variants the image's
  boards use. In an image of one board that is one variant, so a `match` is no code.
- **Dispatch per flush, audio buffer or I2C command,** never per sample or pixel. Pins are
  esp-hal's erased pins; the DMA channels are fixed by role (the ESP32's with their ports).
- **8 MB boards get another partition table with their shared image** (`partitions-8mb-v2.csv`):
  slots of 3.75 MB, 192 kB for files. Its `kv` lies where the old table has files, so the first
  install starts fresh, and the installer erases the whole flash then. The released e-paper keeps
  the old table: an update over the air cannot change it.
- **An image leaves 32 KiB free in its boards' smallest slot,** or it does not build.
- **One image for all ESP32-P4 boards** (`p4`), rectangular and round: 3.56 MB of their 6 MB
  slot, 81 kB more than the rectangular boards' alone, 1.3 kB of RAM. All have one partition
  table (16 and 32 MB flash), the log on UART0 and the same C6 link.
- **Buffers whose size depends on the board** (audio rings, the panel's DMA and bounce buffers)
  come from the internal heap, which is larger by as much. The ESP32's boards need the same ones:
  there they stay statics.

## Limits

- All five UIs in one S3 image, with the compact boards' drivers only, are 4,108,864 B.
- Releases and the installer use the images of one board.

## Why

- The images of one group differ by under 2 %, yet every board is a build, a link and two release
  files.
- The id's place is the same in all partition tables, so one image needs to know no flash size.
- The PSRAM check: an octal PSRAM holds GPIO33 to 37, which a board with a quad one may drive.
  A P4's has pins of its own: no check there.
