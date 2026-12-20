# ssd1306

Drives an SSD1306 or SH1106 monochrome OLED over I2C: the set-up (built at compile time from a
`Panel`), page writes from a 1-bit framebuffer, contrast, inversion, display on/off. The
chips' mirrors are set in the controller; a quarter turn is done while packing the pages.

**Not here:** the I2C bus set-up, the reset line (most modules have none), the picture.

**Layer:** drivers (`drivers/display`), over `embedded-hal`; used by the firmware's board runtime.

**Descriptor:** the panel's part names the chip (`ssd1306` or `sh1106`) and its `address` (0x3C,
or 0x3D with SA0 high). `[station.screen]` gives the rest:

| Field | Panel | Meaning |
| --- | --- | --- |
| `pixels = [w, h]` | `width`, `height` | the glass's columns and COM lines (128 × 64, 128 × 32) |
| `offset = [x, 0]` | `x_offset` | the glass's first RAM column (2 for a 128-wide SH1106 glass) |
| `mirror_x`, `mirror_y` | `mirror_x`, `mirror_y` | A1h segment remap, C8h COM scan |
| `swap_xy` | `swap_xy` | the picture a quarter turn from the glass |
| `contrast` | `contrast` | 81h after the set-up |
| `invert` | `invert` | A7h |

The 0.96"/0.91" modules of xiaozhi's boards need both mirrors (`DISPLAY_MIRROR_X/Y`).
