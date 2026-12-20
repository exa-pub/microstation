# tas2780

TI TAS2780 mono smart amplifier on I2C: ESPHome's set-up (TI's initialisation values, power
mode, 32-bit I2S slot, interrupts masked), activate, mute, volume, shutdown.

**Not here:** I2S (the Satellite1's XMOS feeds it), the SDZ pin, the limiter, brown-out and
sense settings beyond the defaults, interrupt handling.

**Layer:** drivers (`drivers/audio`), over `embedded-hal-async`; used by the firmware's board
runtime.

**Descriptor:** `[[wiring.part]]` `chip = "tas2780"`, `bus`, `address` (0x38–0x3F; 0x3F on the
Satellite1), optional `power_mode`, `amp_level`, `channel` (ESPHome's defaults 2, 8, mono).
`init` after the XMOS runs its I2S clocks, `activate` to play.
