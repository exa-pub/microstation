# tca9554

Drives the 8-bit I2C IO expanders with the PCA953x register map: TCA9554, TCA9554A, PCA9554 and
PCA9557 (their power-on values and IO0 differ; `init` makes them alike). Pins as outputs and
inputs, register access.

**Not here:** the address, what the pins are wired to, the INT line, 16-bit parts (TCA9555,
XL9555, XL9535: another crate).

**Layer:** drivers (`drivers/misc`), over `embedded-hal`; used by the firmware's board runtime.

**Descriptor:**
- `[[wiring.part]]`: `chip = "tca9554"` or `"pca9557"`, `bus`, `address` (TCA9554 0x20–0x27,
  TCA9554A 0x38–0x3F, PCA9557 0x18–0x1F), `int` (TCA9554 only).
- `[wiring.lines]`: a pin as `"<id>.p<n>"` (n = 0..7) with `active`. The board runtime calls
  `init` with every output line at its off level, then `set_pin`; `pin` reads an input.
