# es8311

The ES8311 mono codec: set-up at 16 or 24 kHz (I2S slave, MCLK = 256 fs, or BCLK × 8 on a board
without MCLK), microphone gains,
DAC volume, mute, the DAC signal as an echo reference in the right slot, power-down.

**Not here:** the I2S peripheral, the codec's supply and the amplifier, resampling.

**Layer:** drivers (`drivers/audio`), over `embedded-hal-async`; used by the firmware's board runtime.

As the speaker's DAC next to an ES7210 (the ESP32-S3-BOX pattern): the same `init` (MCLK =
256 fs from the SoC, one rate for both), then `set_mic_mute(true)`, the vendor's DAC-only state.
