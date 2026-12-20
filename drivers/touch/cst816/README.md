# cst816

Hynitron CST816S/T/D and CST820 touch controllers over I2C: reset, probe by chip ID, auto-sleep
off, the finger and the gesture register, deep sleep. In standby the chip does not acknowledge
its address; a read takes that for "nobody touches it".

**Not here:** the INT pin and its polling, the transform to the panel ([touchpoints](../touchpoints/README.md)),
key areas beyond the glass.

**Layer:** drivers (`drivers/touch`), over `embedded-hal`; used by the firmware's board runtime.

**`board.toml`:** `[[wiring.part]]` `chip` (`cst816`, `cst820`), `address` (0x15), `int`, `reset`;
in `[station.input]` whether to disable auto-sleep, and the points where a panel reports its key areas
(Xingzhi Metal: (20, 600), (40, 600), (60, 600)).
