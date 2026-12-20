# touchpoints

What every touch driver reports (up to N points and the touch keys held) and the board's
`Transform` from the chip's coordinates to the panel's: mirror, then swap, then scale, in
esp_lcd_touch's order, so a vendor BSP's flags carry over.

**Not here:** reading a chip; choosing the transform (the board runtime builds it from
`board.toml` and applies it).

**Layer:** drivers (`drivers/touch`), no dependencies; used by the touch drivers and the board
runtime.

**`board.toml`, `[input]`:** `touch_area` (the chip's range, its axes), `touch_mirror_x`,
`touch_mirror_y`, `touch_swap_xy`, and `touch_size` when the chip's range scales to another
(a GT911 configured for 1024 × 600 on an 800 × 480 panel).
