# es8311

The ES8311 mono codec: set-up at 16 or 24 kHz (I2S slave, MCLK = 256 fs), microphone gains,
DAC volume, mute, the DAC signal as an echo reference in the right slot, power-down.

**Not here:** the I2S peripheral, the codec's supply and the amplifier, resampling.

**Layer:** drivers (`drivers/audio`), over `embedded-hal-async`; used by the firmware's board runtime.
