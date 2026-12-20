# es8388

The ES8388 stereo codec: set-up for 16-bit I2S at MCLK = 256 fs (any rate 8–48 kHz), the ADCs'
inputs and PGAs, the DAC volume, which output pair drives the amplifier or the jack, mutes,
power-down. A board-loopback echo reference is the right ADC's input at 0 dB; it arrives in the
right slot. The codec has no internal loopback.

**Not here:** the I2S peripheral, MCLK, the amplifier's enable, splitting the frame into
microphone and reference (`callaudio`).

**Layer:** drivers (`drivers/audio`), over `embedded-hal-async`; used by the firmware's board
runtime.

`board.toml`:
- `[[wiring.part]]` `chip = "es8388"`, `bus`, `address` (0x10, or 0x11 with CE high), `supply` if switched;
  `output` (`out1`, `out2`, `both`: where the amplifier hangs), `inputs` (left and right:
  `in1`, `in2`, `diff`).
- The I2S bus's `mclk`; the amplifier as a line in `[wiring.lines]` with `active`.
- `[station.audio] echo_ref`: `board-loopback` with the reference on the right input (Yunliao S3), else
  `software-only`. `[station]`: microphone and reference PGA, DAC volume.
