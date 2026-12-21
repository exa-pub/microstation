# aw88298

The Awinic AW88298 mono I2S smart amplifier: set-up for 16-bit I2S (left slot, Philips, a 32 or
64 fs bit clock) at any of its rates (16 and 24 kHz included), boost off, volume, mute, power-down,
the chip ID.

**Not here:** the I2S peripheral, the chip's supply and reset line, resampling.

**Layer:** drivers (`drivers/audio`), over `embedded-hal-async`; used by the firmware's board
runtime.

**Descriptor:**
- `[[wiring.part]]`: `chip = "aw88298"`, `bus`, `address` (0x34–0x37 by AD1/AD0; 0x36 on the CoreS3),
  `reset` (the CoreS3: AW9523B p2, active low), `supply` (the CoreS3: AXP2101 `aldo1`).
- `[station.audio] speaker = "<id>"` on the I2S bus's `dout`. `[station]`: the volume.
- The board runtime powers the supply, releases the reset, waits 50 ms (esp_codec_dev's
  timing), then `init` (`init_with` 64 fs beside an ES7210's four TDM slots); `power_down` before holding the reset again.
