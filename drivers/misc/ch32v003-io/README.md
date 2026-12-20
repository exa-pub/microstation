# ch32v003-io

Drives Waveshare's IO-expander firmware on a CH32V003 or CH32V006: eight pins as outputs and
inputs, the PWM output (the backlight), the ADC. The register map is that of Waveshare's
`custom_io_expander_ch32v003`; the driver keeps the direction and output it wrote, as that
driver does, since reading them back is not documented.

**Not here:** the address, what the pins are wired to, the battery behind the ADC.

**Layer:** drivers (`drivers/misc`), over `embedded-hal`; used by the firmware's board runtime.

**Descriptor:**
- `[[wiring.part]]`: `chip = "ch32v003"` (or `"ch32v006"`), `bus`, `address = 0x24`.
- `[wiring.lines]`: a pin as `"<id>.p<n>"` (n = 0..7, Waveshare's EXIOn) with `active`; the PWM
  as `"<id>.pwm"` (the backlight, the panel part's `backlight`). The board runtime calls `init`
  with every output line at its off level, then `set_pin`; `pin` reads an input.
