# pcm5122

TI PCM5122 stereo DAC on I2C: ESPHome's set-up (I2S, PLL from BCK), volume, soft mute,
standby, the power state.

**Not here:** I2S (the Satellite1's XMOS feeds it), the XSMT pin, the amplifier.

**Layer:** drivers (`drivers/audio`), over `embedded-hal-async`; used by the firmware's board
runtime.

**Descriptor:** `[[wiring.part]]` `chip = "pcm5122"`, `bus`, `address` (0x4C–0x4F; 0x4D on the
Satellite1), `xsmt` (a line, if wired: low through `init`, high after).
