# MIPI-DSI panels: one framebuffer in PSRAM, restarted every frame

## Decision

- A DSI panel (the ESP32-P4's boards) is set up in command mode, DCS packets through the DSI
  host (`drivers/display/dsi-panel`: the controller's prefix as each esp_lcd driver sends it,
  the glass's vendor table, its DPI timing, all data with their sources). Then the host
  streams the framebuffer in video mode, RGB565, for ever.
- The framebuffer is the one picture, in PSRAM, drawn in place (no second buffer, no copy).
  The DSI's DMA (DW-GDMA) reads it past the caches: a flush writes the dirty rows back.
- A glass mounted upside down (`rotation = 180`, the CoreP4X) is the exception: the DMA reads
  forwards only, so a flush copies the dirty rows, turned, into a second buffer it streams.
- The stream starts on the APP core, which owns the framebuffer: its interrupt runs beside
  the UI.
- **One frame per transfer.** The DMA's one descriptor covers the frame and is marked last;
  the transfer-done interrupt marks it valid again and enables the channel for the next
  frame, as ESP-IDF's DPI panel does. Vendored esp-hal ran a ring of two descriptors re-armed
  on block interrupts its descriptors never ask for: the stream stopped after a frame.
- The backlight is the LEDC's PWM at 25 kHz. esp-hal 1.2.3 has no LEDC for the P4: one
  timer and one channel by their registers (`assemble/ledc_p4.rs`).

## Why

- The P4's hex PSRAM (16 lines, DDR) has the bandwidth the S3's octal PSRAM lacks: an
  800 × 1280 stream at 69 Hz reads 140 MB/s. The S3's bounce buffers in internal RAM
  ([rgb-panels.md](rgb-panels.md)) are not needed, and the DMA needs no CPU.
- Restarting per frame is what esp-idf runs on these boards; m5emu models that DMA so.

## Limits

- No tearing control: a flush can land in the middle of a frame (one frame shows half of it).
- While the flash is written the caches are off; whether the DMA's PSRAM reads stall then is
  for hardware to tell.
