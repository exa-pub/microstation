# st77922

The touch side of the ST77922 display controller over I2C: reset, the number of points it
reports, the information byte and up to five point records.

**Not here:** the display side ([dcs-qspi](../../display/dcs-qspi/README.md)), the INT pin and
its polling, the transform ([touchpoints](../touchpoints/README.md)).

**Layer:** drivers (`drivers/touch`), over `embedded-hal`; used by the firmware's board runtime.

**`board.toml`:** `[[wiring.part]]` `chip` (`st77922`), `address` (0x55), `int`, `reset` (LCDWIKI
ES3C35P: GPIO 47 and 48).
