# rgb-panel

RGB-interface TFT panels: the controller's set-up over 3-wire serial (nine-bit words,
bit-banged through any three lines: GPIOs or an IO expander's pins), its vendor tables, and
the RGB stream's timing per glass. ST7701S, GC9503 and the ST7262 (strapped, no set-up).

**Not here:** the LCD_CAM peripheral and the frame buffer (below), the backlight, the panel's
reset line and supply, touch (`gt911`, `ft6336u`). MIPI-DSI ST7701S (P4) is not this bus.

**Layer:** drivers (`drivers/display`), over `embedded-hal`; used by the firmware's board runtime.

**Descriptor:**
- `[[wiring.part]]`: `chip` (`st7701s`, `gc9503`, `st7262`), `table` (an `init` constant), `cs`,
  `scl`, `sda` as `<gpio>` or `<expander>.p<n>`, optional `reset`.
- `[station.screen]`: `pixels`, `colmod` (16 or 18 bits), `madctl` (00h; GC9503 10h).
- `[rgb]`: `pclk_hz`, `hsync`/`vsync` = `[pulse, back, front]`, `pclk_active_neg`, the
  `pclk`, `de`, `hsync`, `vsync` pins and `data` (16 pins, B0 first), `bounce_lines`.
- On the YuYing 3.13" the 3-wire SCL and SDA are R3 and R4: the set-up runs before LCD_CAM
  takes the pins.

| Board | Controller, table | Timing | 3-wire on |
| --- | --- | --- | --- |
| ESP32-S3-LCD-EV-Board (+ v1.4) | GC9503, `GC9503` | `RGB_480X480` | TCA9554 p1 cs, p2 scl, p3 sda |
| ESP32-S3-LCD-EV-Board-2 | ST7262 | `ST7262_EV_BOARD_2` | none |
| Waveshare S3 Touch LCD 4B | ST7701S, `ST7701S_WAVESHARE_4B`, 18 bit | `RGB_480X480` | TCA9554 p0 cs, p2 scl, p1 sda |
| Waveshare S3 Touch LCD 4.3C / 7C | ST7262 | `ST7262_WAVESHARE_4_3C` / `_7C` | none |
| Kevin YuYing 3.13" | GC9503, `GC9503_YUYING_376X960` | `RGB_376X960` | GPIO 48 cs, 17 scl, 16 sda |

## LCD_CAM integration (board runtime, unverified on hardware)

The vendored esp-hal has `lcd_cam::lcd::dpi::Dpi`; `Timing` maps onto its `FrameTiming`
(`h_total`, `h_blank_front` = sync + back porch, the same vertically), 16-bit mode, RGB565
little-endian words. What it needs around it:

- **Frame buffer in PSRAM:** RGB565, `frame_bytes` (460,800 B at 480×480, 768,000 B at
  800×480); one buffer and partial redraws, or two (1.5 MB at 800×480) to avoid tearing.
  With 8 MB PSRAM and a call's ~2.25 MB this fits.
- **Bounce buffers:** esp-idf streams through two internal-RAM buffers of N lines (10 to 20
  on these boards: 19–32 KB), refilled from PSRAM on each DMA end-of-buffer interrupt, so a
  slow PSRAM read never starves the panel. esp-hal has no such mode: a ring of two
  descriptors over internal buffers and an IRAM interrupt that copies the next lines, on
  the UI core. The copy is CPU time (32 MB/s at 16 MHz); the alternative, DMA straight from
  the PSRAM buffer (`send(true, ..)` looping), costs no CPU but shifts the picture when the
  bus is busy.
- **pclk and PSRAM bandwidth:** while a line is visible the panel reads 2 bytes a clock
  (`peak_read_bytes_per_s`: 32 MB/s at 16 MHz, 36 MB/s at 18 MHz), continuously, beside the
  call's audio rings, TLS records and UI drawing. Octal PSRAM at 80 MHz DDR moves at most
  160 MB/s raw; the sources run 16–18 MHz. Stay there; quad PSRAM halves the headroom.
- **Flash writes** (kv, updates) switch the cache off: no PSRAM reads, so the stream
  underruns for the write's length. The refill must sit in IRAM and skip, and the frame
  restart at the next VSYNC (esp-idf's `RESTART_IN_VSYNC`); esp-idf avoids the gap by
  running code from PSRAM (`SPIRAM_XIP_FROM_PSRAM`).
