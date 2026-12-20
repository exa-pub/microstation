# cst92xx

Hynitron CST9217 and CST9220 touch controllers over I2C: reset, probe (resolution, chip type,
protocol), two-finger reports with their acknowledgement, sleep.

**Not here:** the INT pin and its polling, the transform to the panel
([touchpoints](../touchpoints/README.md)), gestures and key reports.

**Layer:** drivers (`drivers/touch`), over `embedded-hal`; used by the firmware's board runtime.

**`board.toml`:** `[part.<id>]` `chip` (`cst9217`, `cst9220`), `addr` (0x5A), `int`, `reset`;
in `[input]` the transform (Waveshare AMOLED 1.75: mirrored in both axes, per its BSP).
