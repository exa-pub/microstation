# RGB panels: a stream from bounce buffers, refilled by DMA

## Decision

- An RGB (DPI) panel is fed by LCD_CAM, frame after frame, from two bounce buffers in internal
  RAM (`[station.screen] bounce_lines` lines each, 10 by default), never from PSRAM directly.
- The stream's descriptors span one frame, segment by segment, the buffers in turn, in a ring.
  At a segment's end (GDMA EOF, an interrupt on the APP core) a second GDMA channel copies the
  segment after next, memory to memory, from the framebuffer into the buffer just sent. The
  CPU only starts the copy. Which segment ended is read from GDMA (the EOF descriptor), never
  counted.
- The framebuffer stays the one picture: the stream shows it as drawn. A flush writes the dirty
  rows back from the cache, since the copies read PSRAM. Its pixels are stored low byte first,
  as LCD_CAM sends them (the other panels take theirs high byte first, and so does a shared
  image, where LCD_CAM turns each pair).
- The controller's 3-wire set-up is bit-banged before the stream takes the pins, on SoC pins or
  on a TCA9554 (`rgb-panel`); a strapped ST7262 needs none.
- The vendored esp-hal is unchanged: its `Dpi` takes the ring as a `DmaTxBuffer`, and the copy
  channel is a handful of GDMA registers.

## Why

- DMA straight from PSRAM costs no CPU, but a busy PSRAM bus shifts the picture, and while the
  flash is written (kv, updates) the cache is off and PSRAM cannot be read: the stream
  underruns and must restart at VSYNC.
- From internal RAM the stream never underruns. During a flash write both cores hold their
  interrupts, the copies wait, the panel shows the old buffers (repeated bands) for the write's
  milliseconds, and the next interrupt copies the right lines. No restart, no drift.
- Copying with the CPU, as esp-idf's bounce buffers do, costs two bytes a pixel clock. In
  m5emu (realistic cache timing, 800 × 480 at 16 MHz, 39 Hz) that took 75 % of the APP core
  and calls lost microphone samples; the DMA copy takes about 0.1 %.
- A late copy only shows a band of the previous frame once; it is counted (`LCD_LOST`).

## Limits

- The PSRAM traffic stays: about 30 MB/s at 800 × 480 and 16 MHz beside the call's. Octal
  PSRAM only; quad PSRAM halves the headroom. Measure on hardware before raising the clock.
- Each bounce buffer costs internal RAM (16 kB at 800 px wide), taken from the internal heap.
  An 800 × 480 board has the least left of all: 8 to 10 kB at the lowest in a call (m5emu, 19 of
  the 22 frames the radio may hold alive at once). Nothing larger fits beside a call there.
