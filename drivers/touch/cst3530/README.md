# cst3530

Hynitron CST3530 touch controller over I2C (M5Stack CoreP4X): its start-up words, the
checksummed report (up to five fingers) and its clear, sleep.

**Not here:** the INT pin and its polling, the transform to the panel
([touchpoints](../touchpoints/README.md)), the reset line, keys.

**Layer:** drivers (`drivers/touch`), over `embedded-hal`; used by the firmware's board runtime.

**`board.toml`:** `[[wiring.part]]` `chip = "cst3530"`, `address` (0x1A; Waveshare's 0x58), `int`.
