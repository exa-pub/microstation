# es8156

The ES8156 stereo DAC: set-up as an I2S slave from MCLK, digital volume, mute, power-down.

**Not here:** the I2S peripheral, MCLK, the microphones' ADC (an ES7243E on the boards known),
the amplifier.

**Layer:** drivers (`drivers/audio`), over `embedded-hal-async`; used by the firmware's board
runtime.

`board.toml`: `[[wiring.part]]` `chip = "es8156"`, `bus`, `address` (0x08), `i2s`; `[station.audio]
codec` names it, `mic` the ADC; `[station.codec] dac_att_half_db`.
