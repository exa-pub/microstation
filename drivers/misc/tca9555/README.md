# tca9555

Drives the 16-bit I2C IO expanders with the PCA9555 register map: TCA9555, TCA9535, XL9555 and
XL9535. Pins 0–15 (P0.0–P0.7, then P1.0–P1.7) as outputs and inputs, register access.

**Not here:** the address, what the pins are wired to, the INT line, 8-bit parts (`tca9554`).

**Layer:** drivers (`drivers/misc`), over `embedded-hal`; used by the firmware's board runtime.

**Descriptor:**
- `[[wiring.part]]`: `chip = "tca9555"`, `"xl9555"` or `"xl9535"`, `bus`, `address` (0x20–0x27), `int`.
- `[wiring.lines]`: a pin as `"<id>.p<n>"` (n = 0..15) with `active`. The board runtime calls
  `init` with every output line at its off level, then `set_pin`; `pin` and `pins` read inputs.
