# lipo-gauge

A single LiPo cell's state of charge from its voltage: a discharge curve, smoothing and steps
that do not flicker, charging and absent cells.

**Not here:** measuring the voltage (ADC, divider) and power chips with their own gauge.

**Layer:** drivers (`drivers/power`), no HAL; used by the firmware's board runtime.
