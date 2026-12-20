# st7305

Drives a Sitronix ST7305 reflective monochrome LCD over SPI with CS and DC pins: the vendor's
set-up (built at compile time with the panel's inversion), display on/off, and windows in the
chip's units (12 sources × 2 gates) packed from a 1-bit framebuffer. The glass's mounting is
data: a `Panel`.

**Not here:** pins, the bus set-up, the reset pulse (vendor: 50 ms high, 20 ms low, 50 ms
high), the TE line, the picture.

**Layer:** drivers (`drivers/display`), over `embedded-hal`; used by the firmware's board runtime.

**Descriptor:** the panel's part names the chip (`st7305`), its `cs`, `dc` and `reset` lines.
`[station.screen]` gives the rest:

| Field | Panel | Meaning |
| --- | --- | --- |
| `pixels = [w, h]` | `width`, `height` | the picture (400 × 300 on the RLCD 4.2) |
| `offset = [cu, ru]` | `col_offset`, `row_offset` | the glass's first column unit and row unit (12h, 0) |
| `swap_xy` | `swap_xy` | the picture's x along the gates (true on the 4.2") |
| `mirror_x`, `mirror_y` | `mirror_x`, `mirror_y` | counted from the far edge before the swap (`mirror_y` on the 4.2") |
| `invert` | `invert` | INVON: a set bit is white (the vendor's) |
