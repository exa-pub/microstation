# ESP32-P4: the station on RISC-V

## Decision

- **P4 silicon v3 (P4X) only.** esp-hal lays out RAM for the v3 ROM; the image is built with
  Zba, Zbb and Zbs, which v3 has (ChaCha20 a third faster, SHA-256 a quarter).
- **The P4 builds the station's binary.** Its WiFi is the ESP32-C6 behind ESP-Hosted
  ([esp-hosted.md](esp-hosted.md)); screen, touch and audio are absent until their drivers
  exist (the headless profile, no microphone: WiFi is set up on the console in tests).
- **Updates are the other chips':** same package, slots, trial and rollback. The image
  header's chip id comes from the descriptor's chip (`fwupdate::image::chip_of_soc`, a
  `const fn`). The running slot is the flash page the MMU maps for the application
  descriptor; the P4 reads its MMU through MSPI0's item registers.
- **Backtraces need frame pointers** on RISC-V (`force-frame-pointers`).
- **MbedTLS's C is built by Espressif's RISC-V GCC** (`riscv32-esp-elf`, pinned beside espup),
  with the Rust code's hard-float ABI. The C library calls the Xtensa images take from newlib come from
  `tinyrlibc` (`strchr`, `strstr`).
- **Portable crypto:** `chachapoly` and curve25519-dalek run their Rust paths; no RISC-V
  assembly until a board shows it is needed.

## Cost

In m5emu (one instruction per cycle, no cache model; silicon is slower):

| | cycles |
| --- | --- |
| ChaCha20-Poly1305, a record opened in place | 35 per byte |
| AES-128-GCM (MbedTLS) | 276 per byte |
| P-256 key pair + shared secret (MbedTLS) | 20 M |
| TLS 1.3 handshake, both sides in one image | 92 M |

A call's downlink (about 10 kB/s) costs under 0.1 % of a 360 MHz core; ChaCha20 stays first.

## Image

- **Two 6 MB slots** (`firmware/partitions-p4.csv`, 16 MB flash): room for a large screen's
  fonts. esp-hal's `memory.x` maps the same 6 MB for code and read-only data (vendored; the
  flash MMU reaches 64 MB). The IDF bootloader maps it as built: m5emu boots an image whose
  code starts past 4 MB.
- The station with a DSI panel, touch and audio takes 3.4 MB (the P4-LCD-8's production image).

## Proof

`tests/soc_p4.py` in m5emu: panic and backtrace, the watchdog's reset and the next boot's
record of it, an update from a file through the other slot and its confirmation, MbedTLS's
self tests, a handshake inside the image and `tlsrec` records both ways (the console's `crypto`
and `tls`, bring-up builds). m5emu needs `tools/ci/m5emu-p4-rng.patch`: its P4 has no random
number registers; and `m5emu-gdma-outfifo.patch` for audio: its DMA's FIFO read empty while a
transfer ran, and esp-hal's start waits for the first data in it.
