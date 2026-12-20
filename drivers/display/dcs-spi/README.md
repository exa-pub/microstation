# dcs-spi

Drives a MIPI-DCS TFT controller over SPI with CS and DC pins: software reset, its set-up
table, COLMOD, MADCTL, inversion, sleep out, display on/off, and pixel writes into a window
in one chip select. One driver for ILI9341, ILI9342C, ST7789 (V, V2, P, P3), ST7796,
ST7735S, GC9107, GC9309NA, GC9A01, GC9D01N, NV3023, NV3030B and JD9853; what differs is
data: a `Panel` and the controller's table in `init` (source noted on each).

**Not here:** pins, bus set-up and DMA chunking, the reset line and supply, the backlight,
the framebuffer. QSPI panels ([dcs-qspi](../dcs-qspi/README.md)), RGB and DSI panels.

**Layer:** drivers (`drivers/display`), over `embedded-hal`; used by the firmware's board runtime.

**Descriptor:** the panel's part names the chip (which picks the table), its `cs`, `dc` and
optional `reset` line (none: the runtime calls `soft_reset` first). `[station.screen]` gives the rest:

| Field | Panel | Meaning |
| --- | --- | --- |
| `pixels = [w, h]` | `width`, `height` | the picture as the UI addresses it, after a swap |
| `offset = [x, y]` | `x_offset`, `y_offset` | its first column and row in the controller's RAM, as addressed under MADCTL (a mirrored axis counts from the RAM's far end) |
| `swap_xy`, `mirror_x`, `mirror_y` | `madctl` MV, MX, MY | the glass's mounting |
| `bgr` | `madctl` BGR | the glass's colour filter order |
| `invert` | `invert` | INVON for normally-black (IPS) glass |

These match xiaozhi's `DISPLAY_SWAP_XY`, `DISPLAY_MIRROR_X/Y`, `DISPLAY_RGB_ORDER`,
`DISPLAY_INVERT_COLOR` and `DISPLAY_OFFSET_X/Y`.
