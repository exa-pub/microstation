# Third-party components

MicroStation's own code is under the MIT licence ([LICENSE](LICENSE)). This file credits what
others wrote that the repository contains or the firmware images link. Crates fetched from
crates.io at build time keep their own licences; all of them are permissive (MIT, Apache-2.0,
BSD, ISC, Zlib and similar).

## Vendored crates

Copied into the repository and patched: each directory keeps the upstream licence files; the
changes are in the `.patch` file next to it.

| Component | Where | Licence | Copyright |
| --- | --- | --- | --- |
| esp-hal 1.2.3 | `firmware/vendor/esp-hal` | MIT OR Apache-2.0 | the esp-rs contributors |
| esp-radio 1.0.0-beta.1 | `firmware/vendor/esp-radio` | MIT OR Apache-2.0 | the esp-rs contributors |
| esp-radio-rtos-driver 0.4.2 | `firmware/vendor/esp-radio-rtos-driver` | MIT OR Apache-2.0 | the esp-rs contributors |
| mbedtls-rs 0.4.0 | `firmware/vendor/mbedtls-rs` | MIT OR Apache-2.0 | the mbedtls-rs contributors |
| wasmi 2.0.5, wasmi_ir 2.0.5 | `firmware/vendor/wasmi`, `firmware/vendor/wasmi_ir` | MIT OR Apache-2.0 | Robin Freyler and the wasmi contributors |
| wasmparser 0.228.0 | `firmware/vendor/wasmparser` | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | the Bytecode Alliance contributors |
| littlefs-rust-core 0.1.0 | `crates/vfs/vendor/littlefs-rust-core` | BSD-3-Clause (`LICENSE`) | Yona Appletree; a port of littlefs, © Arm Limited and the littlefs authors (`LICENSE.littlefs`) |

## Installer page

`web/flash/public`: esptool-js 0.7.1 (Apache-2.0, © Espressif; with pako and atob-lite: MIT,
Zlib) and subsets of the fonts below.

## Code written after other projects

| What | Where | Source | Licence |
| --- | --- | --- | --- |
| Acoustic echo canceller | `crates/audiokit/src/aec.rs` | speexdsp `mdf.c`, © 2003-2008 Jean-Marc Valin (the notice is repeated in the source file) | BSD-3-Clause |
| ES8311 codec register sequence | `boards/epaper-1in54-v2/bsp/src/es8311.rs` | Espressif `esp_codec_dev` (`device/es8311/es8311.c`), re-implemented | Apache-2.0 |
| E-paper waveform tables `LUT_FULL`, `LUT_PARTIAL` | `boards/epaper-1in54-v2/bsp/src/epd/lut.rs` | Waveshare's e-Paper library (`EPD_1in54_V2.c`), copied as data | MIT-style permission notice, © Waveshare |

## Linked into the firmware images (fetched at build time)

| Component | Licence | Note |
| --- | --- | --- |
| Mbed TLS (through `mbedtls-rs-sys` 0.4.0) | Apache-2.0 OR GPL-2.0-or-later; used under Apache-2.0 | © The Mbed TLS Contributors |
| Espressif WiFi, PHY and system libraries (`libnet80211`, `libpp`, `libphy`, `libcore`, …) through `esp-wifi-sys-esp32*` and `esp-phy` | Apache-2.0 (the licence of ESP-IDF) | binary blobs © Espressif Systems; not in this repository |
| ESP-IDF second-stage bootloader (written by espflash) | Apache-2.0 | © Espressif Systems |
| nanomp3-core 0.2.0 | MIT OR Apache-2.0 | a port of minimp3 (CC0) |

## Fonts, icons and certificates

| What | Where | Licence |
| --- | --- | --- |
| Inter, Inter Display | `crates/uikit/assets/fonts/Inter-*`, `InterDisplay-*` (rasterised there into `src/gen/`) | SIL Open Font License 1.1 (`Inter-LICENSE.txt`), © The Inter Project Authors |
| JetBrains Mono | `crates/uikit/assets/fonts/JetBrainsMono-*` | SIL Open Font License 1.1 (`JetBrainsMono-OFL.txt`), © The JetBrains Mono Project Authors |
| Material Icons Round | `crates/uikit/assets/fonts/MaterialIconsRound-*` (rasterised there into `src/gen/`) | Apache-2.0 (`MaterialIcons-LICENSE.txt`), © Google |
| Root CA certificates (GTS Root R1, R4; Amazon Root CA 1) | `firmware/certs/` | public certificates, distributed by their issuers |

## Bot avatars

The avatar outlines in `crates/uikit/assets/avatars/` are the official Grok app's artwork, used as
is. They are not under the MIT licence; all rights in them are held by their owner.

## Test audio

`tools/grokctl/assets/dictation-16k.wav` and `question-16k.wav` are synthetic speech from the
Kokoro v1.0 synthesiser (Apache-2.0); `tools/grokctl/assets/make-test-audio.py` writes them. The
MP3 fixtures in `crates/audiokit/tests/data` are formant-synthesised by `audiokit::synth`
(`crates/audiokit/tools/mkfixtures`). No human voice is recorded in the repository.

## Wake-word models

The "Hey Grok" models in `crates/wakeword/models/*.wwm` are our own weights, trained or
evaluated with `tools/wakeword-train` on the data sets below; none of their audio is in the
repository. Some allow only non-commercial use: see the
[notice](docs/decisions/wake-word-training-data.md) before using the models.

| Data set | Used for | Licence |
| --- | --- | --- |
| Piper voices (rhasspy/piper-voices), trained on LibriTTS-R, VCTK, L2-ARCTIC, CMU ARCTIC and others | synthetic positives and confusables | per voice (model card) |
| Kokoro v1.0 voices | synthetic speech (evaluation only) | Apache-2.0 |
| LibriSpeech | negatives (training and evaluation) | CC BY 4.0 |
| FLEURS | Russian negatives | CC BY 4.0 |
| VCTK | through the Piper voices | CC BY 4.0 |
| AMI Meeting Corpus | negatives | CC BY 4.0 |
| DEMAND | noise | CC BY-SA 3.0 |
| MUSAN | noise, music, speech negatives | mixed (CC and public domain, per file) |
| MIT Acoustical Reverberation Scene Statistics | room impulse responses | as published by the McDermott Lab |
| ESC-50 | environmental sound negatives | **CC BY-NC 3.0** (non-commercial) |
| L2-ARCTIC | accented speech, through a Piper voice | **CC BY-NC 4.0** (non-commercial) |
| GTZAN | music negatives | no clear licence (research use) |
| YODAS (espnet/yodas1.1) | unseen audio for the presets (false accepts) only | CC BY (per source video) |
