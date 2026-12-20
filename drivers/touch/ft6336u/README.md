# ft6336u

Reads the FT6336U and the FocalTech touch controllers with its report registers (FT6206/FT6236,
FT5x06/FT5336, FT3168, FT6146): the chip ID, the number of touches and up to five points.

**Not here:** the address, the INT pin and its polling, mapping points to screen and keys.

**Layer:** drivers (`drivers/touch`), over `embedded-hal`; used by the firmware's board runtime.

**`board.toml`:** `[[wiring.part]]` `chip` (`ft6336u`, `ft5x06`, `ft3168`, `ft6146`), `address` (0x38),
`int`, `reset`; the transform fields in [touchpoints](../touchpoints/README.md).
