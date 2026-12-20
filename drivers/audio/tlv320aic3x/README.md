# tlv320aic3x

TI TLV320AIC3204 and TLV320AIC3104 codecs behind an XMOS voice processor. The AIC3204 (Voice
PE, ReSpeaker Lite) is set up by the host as a DAC on the XMOS's I2S link (ESPHome's
sequence), then volume and mute. The AIC3104 (ReSpeaker XVF3800) is set up by the XVF3800
firmware; the host only changes its DAC volume, mute and output levels.

**Not here:** I2S and its clocks (the XMOS drives BCLK, WCLK and MCLK), the analog amplifier's
enable, the codecs' ADC paths (the microphones are the XMOS's).

**Layer:** drivers (`drivers/audio`), over `embedded-hal-async`; used by the firmware's board
runtime.

**Descriptor:** `[[wiring.part]]` `chip = "tlv320aic3204"` or `"tlv320aic3104"`, `bus`, `address`
(0x18). AIC3204: `init` once the XMOS runs (its MCLK clocks the codec), `power_dacs` 2.5 s
later. AIC3104: nothing before the XVF3800 has set it up (about 5 s after its boot).
