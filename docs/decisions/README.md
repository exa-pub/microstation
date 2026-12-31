# Decisions

The choices the code does not explain, and why. A record states the decision as it stands;
when it changes, the record is rewritten.

| Record | Decision |
| --- | --- |
| [own-network-stack.md](own-network-stack.md) | own TCP/IPv4 and TLS 1.3 records; the WiFi library keeps the rest |
| [wifi-rx-ring.md](wifi-rx-ring.md) | own WiFi receive ring on the ESP32; the S3 uses the library's |
| [receive-window.md](receive-window.md) | window = taken + 1.2 MB/s × RTT, 24–128 kB; no hold at the access point |
| [tls-tag-in-stream.md](tls-tag-in-stream.md) | received records decrypted in place, their tags checked in the same pass |
| [tls-handshake.md](tls-handshake.md) | ChaCha20 first, P-256 key share, resumption, root CAs only |
| [call-audio-rates.md](call-audio-rates.md) | calls send 16 kHz and receive 24 kHz |
| [call-replay.md](call-replay.md) | uplink changes are measured on recorded calls, replayed on the host |
| [grok-service.md](grok-service.md) | sign-in, tokens, watch, app-run calls, unary dictation, POSIX OS |
| [wifi-setup-by-sound.md](wifi-setup-by-sound.md) | the password arrives as encrypted sound; chime, classic fallback, `?v=2` |
| [ota-rollback.md](ota-rollback.md) | stock bootloader, our own trial and rollback |
| [firmware-updates.md](firmware-updates.md) | where stations fetch updates, by their board, whatever its image; packages unsigned |
| [release-channels.md](release-channels.md) | every merge a candidate, promote to stable; a switch on the device |
| [esp-hal-pinned.md](esp-hal-pinned.md) | esp-hal stays at 1.2.3 with rustc 1.97 |
| [vendored-crates.md](vendored-crates.md) | which upstream crates we patch, and why |
| [board-descriptor.md](board-descriptor.md) | boards as data, drivers as crates |
| [shared-images.md](shared-images.md) | 7 images, one for all boards of a chip and a UI; the board's id on the flash picks its description |
| [spi-panels.md](spi-panels.md) | on the ESP32-S3 an SPI panel gets its pixels from internal RAM, never by DMA from PSRAM |
| [rgb-panels.md](rgb-panels.md) | an RGB panel streams from bounce buffers in internal RAM, refilled from PSRAM by a second DMA channel |
| [dsi-panels.md](dsi-panels.md) | a DSI panel streams the PSRAM framebuffer itself, one DMA transfer per frame; panels as data |
| [ui-frames.md](ui-frames.md) | a UI frame is one step, then the audio runs; the limit every board is tested for |
| [audio-engine.md](audio-engine.md) | one I2S engine for every S3 and P4 audio wiring: codecs, ADCs, I2S and PDM microphones, I2S amplifiers |
| [ui-profiles.md](ui-profiles.md) | four UI profiles by screen and input; compact and round share one focus state machine |
| [ci-boards.md](ci-boards.md) | a pull request builds the images it can affect and runs all of their boards; every version has every image |
| [esp32p4.md](esp32p4.md) | the P4 (v3 only) runs the station; MbedTLS by the RISC-V GCC, portable crypto |
| [esp-hosted.md](esp-hosted.md) | the P4's WiFi: the C6's own ESP-Hosted slave (1.4–3.0), zero-copy SDIO receive, one radio seam |
| [image-size.md](image-size.md) | opt-levels, IRAM placement, flash limits |
| [wasm-runtime.md](wasm-runtime.md) | apps run in wasmi, interpreted, validated on the device |
| [wake-word-training-data.md](wake-word-training-data.md) | the wake word's training data and its licences |
