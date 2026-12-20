# ws2812

Encodes colours for WS2812 and SK6812 addressable LEDs (and their clones: WS2812B/C, SK6812
RGBW) into RMT pulse codes: the bit timing, the colour order, 24 or 32 bits per LED. Pure
computation, testable on the host.

**Not here:** the RMT channel and the latch gap (the board runtime), brightness, effects.

**Layer:** drivers (`drivers/led`), no HAL; used by the firmware's board runtime.

**Descriptor:**
- `[bus.<id>]`: `kind = "rmt"`, `tx` (the data GPIO).
- `[[wiring.part]]`: `chip = "ws2812"` or `"sk6812"`, `bus`, `count`, `order` (`"grb"`, the
  default; `"rgb"`; `"grbw"` for SK6812 RGBW).
- `[wiring.lines]`: one LED as `"<id>.led<n>"` (n = 0..count−1), lit in the colour the UI picks.

**RMT glue (esp-hal 1.2, the integration step):**
- `Rmt::new(RMT, Rate::from_mhz(80))`, a TX channel with `clk_divider(2)` (40 MHz ticks, the
  `tick_hz` given to `Encoder::new`), idle output low, no carrier, on the bus's `tx`.
- A buffer of `symbols(count)` `PulseCode`s: `encode` fills it (the same bit layout, end
  marker included), `transmit` sends it.
- Between two frames the line stays low for at least `RESET_US` (the latch): wait that long
  after a frame before the next.
- A frame longer than the channel's memory (48 codes on the S3, 64 on the ESP32) is refilled by
  esp-hal's writer from the threshold interrupt; a late refill breaks the frame, so the RMT
  interrupt must not wait behind long critical sections.
