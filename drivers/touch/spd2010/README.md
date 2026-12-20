# spd2010

The touch side of the SPD2010 display controller over I2C: reset, the start-up walk to point
mode (one step per read) and packets of up to ten points; a lifted finger is left out.

**Not here:** the display side ([dcs-qspi](../../display/dcs-qspi/README.md)), the INT pin and
its polling, the transform ([touchpoints](../touchpoints/README.md)), gesture packets.

**Layer:** drivers (`drivers/touch`), over `embedded-hal`; used by the firmware's board runtime.

**`board.toml`:** `[[wiring.part]]` `chip` (`spd2010`), `address` (0x53), `int` (TINT, low while a
packet or a start-up step waits: read on it), `reset` (the panel's, on some boards an
expander line).
