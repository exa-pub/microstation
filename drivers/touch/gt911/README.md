# gt911

Goodix GT911 and GT1151 touch controllers over I2C: the reset that straps the address through
INT (low 0x5D, high 0x14), probe, points and touch keys, the configuration and its checksum
(8-bit on the GT911, 16-bit on the GT1151).

**Not here:** the INT pin as an input after reset and its polling, the transform to the panel
([touchpoints](../touchpoints/README.md)).

**Layer:** drivers (`drivers/touch`), over `embedded-hal`; used by the firmware's board runtime.

**`board.toml`:** `[[wiring.part]]` `chip` (`gt911`, `gt1151`), `address` (the one to strap), `int`,
`reset`. Without a reset line the board's pull on INT decides the address.
