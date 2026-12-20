# es8389

The ES8389 stereo codec: set-up for 16-bit I2S with MCLK = 256 fs from the MCLK pin (any rate),
PGA input select and gain, DAC volume, mutes, power-down. Its codec-internal echo reference puts
the right DAC's output into the right capture slot, next to the microphone in the left one.

**Not here:** the I2S peripheral, MCLK, the amplifiers' enable, splitting the frame (`callaudio`).

**Layer:** drivers (`drivers/audio`), over `embedded-hal-async`; used by the firmware's board
runtime.

`board.toml`:
- `[[wiring.part]]` `chip = "es8389"`, `bus`, `address` (0x10–0x13 by AD1/AD0), `supply` if switched;
  `inputs` (left and right: `diff`, `single-a`, `single-b`).
- The I2S bus's `mclk` (required: the driver does not clock from BCLK).
- `[station.audio] echo_ref = "codec-internal"` (BOX2, Korvo-1), or the ES7210's board loopback where
  the ES8389 only plays (Touch-LCD-7C). `[station]`: PGA gain, DAC volume.
