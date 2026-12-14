# Echo path of the Waveshare ESP32-S3-ePaper-1.54

The speaker-to-microphone impulse response of one board, lying flat on a desk without an
enclosure, measured with the bring-up console's `duplex` command. The echo canceller's tests
(`tests/aec.rs`, `crates/callaudio/tests/echo.rs`) replay it.

## Files

| File | Rate | Taps | What |
| --- | --- | --- | --- |
| `ir-24k.csv` | 24 kHz | 512 | measured with 4 s of white noise at 24 kHz |
| `ir-16k.csv` | 16 kHz | 512 | measured with 4 s of white noise at 16 kHz |
| `ir-16k-from-24k.csv` | 16 kHz | 340 | `ir-24k.csv` resampled to 16 kHz |

Text: `#` comment lines, then one tap per line. Tap 0 is the frame in which the sample left
the I2S transmitter; `mic[n] = Σ h[k] · dac[n−k]` in raw 16-bit sample units. Each file is a
least-squares FIR fit of the microphone to the played noise; the recordings are not kept. Use
`ir-16k.csv` for 16 kHz: the codec's filters delay the two rates differently.

## Conditions

ES8311 as set up by `epaper-1in54-v2-bsp`: DAC −20 dB, microphone PGA 30 dB, ADC 24 dB, the DAC
reference in the right ADC slot; NS4150B amplifier on. Test noise peak −12 dBFS, RMS −17 dBFS.

## Findings

- Microphone noise floor with the speaker silent: −48.7 dBFS.
- The echo follows the DAC volume and is linear up to −10 dB; at 0 dB the residual is
  distortion (−30 dBFS), and loud speech at full volume would clip the microphone at these
  gains. The firmware therefore fixes the DAC lower.
- Delay: the onset is about 1 ms and the peak about 1.6–1.8 ms, almost all of it the codec's
  filters. 99 % of the energy lies within the first 5 ms (24 kHz) or 7 ms (16 kHz).
- The reference loopback works: the right slot carries the played samples bit for bit at lag 0,
  so the canceller needs no delay estimation.
