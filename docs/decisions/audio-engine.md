# One audio engine for every S3 and P4 board

## Decision

- Every S3 and P4 board's audio runs on one engine (`firmware/src/assemble/audio_codec.rs`),
  whatever the board wires; the descriptor's parts pick what it sets up (the P4's I2S is the
  S3's block, its registers moved: esp-hal's):
  - a codec on one I2S: ES8311, ES8388, ES8389;
  - an ADC beside it for the microphones: ES7210, ES7243E;
  - without a codec, an I2S amplifier or DAC (MAX98357A, NS4168, PCM510x; an AW88298 set up
    over I2C) and an ADC, an I2S MEMS microphone or a PDM microphone;
  - after a codec, an amplifier switched over I2C (AW87559).
- An amplifier on I2C is set up with the codec and muted while nothing plays. Where the I2S
  has no MCLK and the codecs need one, a clock generator makes it (`[station.audio] mclk`: an
  Si5351 output at 256 fs).
- The speaker's port runs at one rate (`[station.codec] rate`, 24 kHz). A microphone on a port
  of its own runs at the same rate on its own clocks; the engine decimates it to 16 kHz as on
  a shared port. A PDM microphone sits on I2S0, the only port with the PDM filter.
- An I2S MEMS microphone is read as 32-bit words in the slot its L/R strap picks (it needs
  64 bit clocks a frame); its gain and a PDM microphone's are digital, in 6 dB steps. On the
  speaker's port (no codec there: the Otto Robot CAM, the Onju Voice) the port's slots are 32
  bits both ways, the amplifier's word in both.
- `[station.codec]` holds the engine's rate and levels also without a codec chip:
  `mic_adc_db` and `mic_adc_loud_db` are the gain the firmware switches for a loud source;
  `mic_pga_db` only for an ES8311's microphone.
- Without an echo reference (`software-only`) calls take turns, as on the Core2. With one
  (an ES8389's or an ES8311's internal DAC signal, an ES8388's or an ES7210's input wired to
  the speaker, the CoreS3's AW88298 output on the ES7210) calls are full duplex.
- An ES8311 without an MCLK line takes its master clock from BCLK (× 8, 32 bit clocks a frame):
  only with the microphone on the codec, not with a TDM ADC.
- An amplifier without an enable pin is switched by its supply, unless the microphone shares
  that supply: then it is on while the audio runs. A board without an `i2c` bus runs without one.
- A voice DSP (XU316, XVF3800; the firmware in its own flash) is the codec and the microphone:
  32-bit stereo at its rates, resampled at the edge. It cancels the echo: calls run full
  duplex without the station's echo control. An XU316 drives the clocks (the SoC's I2S its
  slave).

## Why

- The engine already solves what every wiring needs: rings that never run dry, the settling
  mute, one resampler for both directions, the codec's lingering. A second module per wiring
  would copy it.
- One rate for both ports keeps one decimator and one clock plan; the call's rates stay as
  decided ([call-audio-rates.md](call-audio-rates.md)). A DSP's rates are its firmware's.
- A DSP takes seconds to boot and its DAC needs its clocks: once at boot, not per stream.
- An I2S amplifier reads the top bits of a 32-bit slot as it reads a 16-bit one, so sharing
  its port with a microphone costs only a transmit ring of 32-bit words.
