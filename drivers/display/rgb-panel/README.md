# rgb-panel

RGB-interface TFT panels: the controller's set-up over 3-wire serial (nine-bit words,
bit-banged through any three lines: GPIOs or an IO expander's pins), its vendor tables, and
the RGB stream's timing per glass. ST7701S, GC9503 and the ST7262 (strapped, no set-up).

**Not here:** the LCD_CAM peripheral and the frame buffer (below), the backlight, the panel's
reset line and supply, touch (`gt911`, `ft6336u`). MIPI-DSI ST7701S (P4) is not this bus.

**Layer:** drivers (`drivers/display`), over `embedded-hal`; used by the firmware's board runtime.

**Descriptor:**
- a bus `kind = "rgb"`: `pclk`, `de`, `hsync`, `vsync`, `data` (16 pins, B0 first; m5emu has
  none);
- the controller's part: `chip` (`st7701s`, `gc9503`, `st7262`), `bus` its 3-wire bus (a `spi`
  bus whose `sclk`, `mosi` are SoC pins or `lines` on an expander), `cs`, optional `reset`;
- `[station.screen]`: `timing` (a `timing` constant), `table` (an `init` constant; default
  per controller), `colmod` (16 or 18), `bounce_lines` (default 10).
- On the YuYing 3.13" the 3-wire SCL and SDA are R3 and R4: the set-up runs before LCD_CAM
  takes the pins.

| Board | Controller, table | Timing | 3-wire on |
| --- | --- | --- | --- |
| ESP32-S3-LCD-EV-Board (+ v1.4) | GC9503, `GC9503` | `RGB_480X480` | TCA9554 p1 cs, p2 scl, p3 sda |
| ESP32-S3-LCD-EV-Board-2 | ST7262 | `ST7262_EV_BOARD_2` | none |
| Waveshare S3 Touch LCD 4B | ST7701S, `ST7701S_WAVESHARE_4B`, 18 bit | `RGB_480X480` | TCA9554 p0 cs, p2 scl, p1 sda |
| Waveshare S3 Touch LCD 4.3C / 7C | ST7262 | `ST7262_WAVESHARE_4_3C` / `_7C` | none |
| Kevin YuYing 3.13" | GC9503, `GC9503_YUYING_376X960` | `RGB_376X960` | GPIO 48 cs, 17 scl, 16 sda |

## LCD_CAM

The stream (`firmware/src/assemble/display_rgb.rs`): bounce buffers in internal RAM refilled
by a memory-to-memory DMA, [decisions/rgb-panels.md](../../../docs/decisions/rgb-panels.md).
`Timing` maps onto esp-hal's `FrameTiming` (`h_blank_front` = sync + back porch, the same
vertically), 16-bit mode, RGB565 low byte first. A pixel clock of 16–18 MHz reads 32–36 MB/s of
PSRAM while a line is visible (`peak_read_bytes_per_s`): octal PSRAM only.
