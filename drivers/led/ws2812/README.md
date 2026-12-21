# ws2812

Encodes colours for WS2812 and SK6812 addressable LEDs (and their clones: WS2812B/C, SK6812
RGBW) into RMT pulse codes: the bit timing, the colour order, 24 or 32 bits per LED. Pure
computation, testable on the host.

**Not here:** the RMT channel and the latch gap (the board runtime), brightness, effects.

**Layer:** drivers (`drivers/led`), no HAL; used by the firmware's board runtime.

**Descriptor:** the wiring's `strip = [{ id, pin, leds }]` (m5emu's); a headless board names it
as its status light, `[station.light] strip`, with `chip = "ws2812"` (default) or `"sk6812"`.

**On the RMT** (`firmware/src/assemble/display_light.rs`): 80 MHz over 2 (the `tick_hz` given to
`Encoder::new`), idle low; the whole frame in the channel's memory, blocks borrowed from the
channels after it (48 codes each), so no refill interrupt has to keep up; the line low for
`RESET_US` after each frame.
