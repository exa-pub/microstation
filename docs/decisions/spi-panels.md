# SPI and quad SPI panels: pixels go through internal RAM

## Decision

- The framebuffer is in PSRAM. Its pixels are copied to a buffer in internal RAM, 8 kB at a time,
  and DMA sends them from there. On the ESP32-S3 the vendored esp-hal does this for every SPI
  write from PSRAM; as released, it lets DMA read PSRAM directly.

## Why

- The S3's SPI does not wait for its DMA. If PSRAM is late once, the SPI repeats one byte to the
  end of the transfer and still reports success: a solid bar 13 rows high on a 320 px screen
  ([issue 86](https://github.com/exa-pub/microstation/issues/86)).
- The bar's colour is the high byte of the last pixel that came, twice: `0x1082`, our background,
  gives blue; a black QR module gives black.
- Measured on an ESP32-S3R8 at 40 MHz with WiFi on, whole screens one after another: 42 of
  28,348 transfers damaged from PSRAM, none of 27,569 from internal RAM.
- **Not aligned transfers alone:** nearly all damaged ones began 8 bytes past a multiple of 16, but
  while the radio started, aligned ones failed too.
- **Not a check and a second try:** the panel would show the bar first, and the cause would stay.

## Cost

- The copy takes about 0.1 ms per 8 kB on the UI's core: 7 % more time per transfer at 40 MHz.
  A faster quad SPI panel pays the same per byte, a larger share of its flush.
