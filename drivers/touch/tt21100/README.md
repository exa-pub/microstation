# tt21100

Parade TT21100 touch controller over I2C (ESP32-S3-BOX, BOX-3 and Korvo-2 variants): reset,
the length-prefixed touch and button reports, power save.

**Not here:** the INT pin and its polling, the transform to the panel ([touchpoints](../touchpoints/README.md)).

**Layer:** drivers (`drivers/touch`), over `embedded-hal`; used by the firmware's board runtime.

**`board.toml`:** `[[wiring.part]]` `chip` (`tt21100`), `address` (0x24), `int`, `reset`.
