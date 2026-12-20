# xmos

XMOS voice processors in front of the microphones: XU316 (FFVA firmware, or FutureProofHomes'
Satellite1 firmware on SPI) and XVF3800. Reset and boot wait, the firmware version, and the
parameters MicroStation sets: what each output slot carries (AEC on or off), the beam, gains.

**Not here:** I2S, the codec or amplifier behind the DSP (`tlv320aic3x`, `pcm5122`,
`tas2780`), firmware updates of the DSP's flash.

**Layer:** drivers (`drivers/audio`), over `embedded-hal`; used by the firmware's board runtime.

**Descriptor:** `[[wiring.part]]` `chip = "xu316"` or `"xvf3800"`, `bus` (I2C, or SPI on the
Satellite1), `address` (0x42, 0x2C), `reset` (active high), `firmware` (`ffva`, `sat1`, `xvf`).
`[station.audio] echo_ref = "dsp"`: the DSP cancels the echo with the playback it forwards; the
host adds no reference. I2S rates are the firmware's: resample at the stream edge.

## I2S per board

| Board | Link, clock master | Rate, format | Slots in (to the host) |
| --- | --- | --- | --- |
| Voice PE | mics BCLK 13, LRCK 14, DIN 15; speaker BCLK 8, LRCK 7, DOUT 10; XMOS | in 16 kHz, out 48 kHz, 32-bit stereo | 0: `CHANNEL_0_STAGE` (ESPHome AGC), 1: `CHANNEL_1_STAGE` (NS) |
| ReSpeaker Lite | one full duplex link LRCK 7, BCLK 8, MCLK 9, DIN 44, DOUT 43; XMOS | 16 kHz (I2S image) or 48 kHz (48k image), 32-bit stereo | as the Voice PE |
| Satellite1 | shared LRCK 7, BCLK 8, MCLK 16, DOUT 9, DIN 15; XMOS | 48 kHz, 32-bit stereo both ways | 0: processed (voice), 1: the wake-word tap |
| ReSpeaker XVF3800 | LRCK 7, BCLK 8, DIN 43, DOUT 44; the host (slave image) or the XVF (master image) | 16 kHz slave image, 48 kHz master image, 32-bit stereo | `AUDIO_MGR_OP_L` / `_R`; stock left comms (8,0); ASR beam is (7,3) with `AEC_ASROUTONOFF` 1 |

Playback goes to the DSP, which passes it to the codec (Voice PE, Lite: AIC3204; XVF3800:
AIC3104) or to the PCM5122 and TAS2780 (Satellite1), which the host sets up on I2C.

## Firmware

No board loads DSP firmware at boot: each XMOS boots from its own flash. The image must be
the I2S one the board expects, put there once:
- Voice PE: FFVA 1.3.1 (`ffva_v1.3.1_upgrade.bin`, 278,528 B), ESPHome pushes it over I2C
  DFU (`dfu` resource, 128-byte blocks) when the version differs.
- Satellite1: `satellite1_xmos.factory.bin` 1.1.0 (212,992 B); its ESPHome writes it into
  the XMOS's SPI flash directly when the XMOS does not answer or reports another version.
- ReSpeaker Lite and XVF3800: Seeed's I2S images, flashed over USB DFU (or I2C DFU by
  formatBCE's ESPHome); sizes not checked.
