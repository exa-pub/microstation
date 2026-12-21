# cst92xx

Hynitron CST9217, CST9220 and CST328 touch controllers over I2C: reset, probe (resolution, chip type,
protocol), two-finger reports with their acknowledgement, sleep.

**Not here:** the INT pin and its polling, the transform to the panel
([touchpoints](../touchpoints/README.md)), gestures and key reports.

**Layer:** drivers (`drivers/touch`), over `embedded-hal`; used by the firmware's board runtime.

**`board.toml`:** `[[wiring.part]]` `chip` (`cst9217`, `cst9220`; the CST328 is m5emu's `cst9220` variant `cst328`), `address` (0x5A, the CST328 0x1A), `int`, `reset`;
the part's `mount` (Waveshare AMOLED 1.75: mirrored in both axes, per its BSP).
