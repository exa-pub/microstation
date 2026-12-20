# ft6336u

Reads an FT6336U capacitive touch controller over I2C: the number of touches and the first point.

**Not here:** the address, the INT pin and its polling, mapping points to screen and keys.

**Layer:** drivers (`drivers/touch`), over `embedded-hal`; used by the firmware's board runtime.
