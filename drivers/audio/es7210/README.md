# es7210

The ES7210 four-channel microphone ADC: which inputs convert and at which gain, standard I2S or
TDM slots on SDOUT1, the clock dividers for an MCLK of any multiple of 256 fs, mute,
power-down. An input wired to the speaker (a board-loopback echo reference) is an input like
the others, usually at a lower gain; which slot it arrives in is `slot()`.

**Not here:** the I2S peripheral, splitting the frame into microphone and reference
(`callaudio`), the ADC's supply.

**Layer:** drivers (`drivers/audio`), over `embedded-hal-async`; used by the firmware's board
runtime.

`board.toml`: `[[wiring.part]]` `chip = "es7210"`, `bus`, `address` (0x40..0x43 by AD1/AD0),
`supply` if switched, `echo_of` and `echo_inputs` (the inputs, from 1, that hear the codec's
output). The I2S bus's `mclk`. `[station.adc]`: `mic_inputs`, microphone and reference gains.
