# es7243e

The ES7243E two-channel microphone ADC: set-up as an I2S slave at MCLK = 256 fs, a PGA gain per
input, mute, power-down. AIN1 is the left slot, AIN2 the right one.

**Not here:** the I2S peripheral, MCLK, the DAC that plays (an ES8156, an ES8311 or an I2S amp).

**Layer:** drivers (`drivers/audio`), over `embedded-hal-async`; used by the firmware's board
runtime.

`board.toml`:
- `[[wiring.part]]` `chip = "es7243e"`, `bus`, `address` (0x10 by default; K10 0x11, SenseCAP Watcher
  0x14), `supply` if switched; `inputs` (AIN1, AIN2: `mic`, `ref`, `none`).
- The I2S bus's `mclk`.
- `[station.audio] echo_ref = "software-only"` on the boards known (Box-Lite, K10, Watcher): none wires
  a reference into AIN2. `[station]`: PGA gains.
