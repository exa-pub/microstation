# ESP32-P4: the station's SoC parts on RISC-V

## Decision

- **P4 silicon v3 (P4X) only.** esp-hal lays out RAM for the v3 ROM; the image is built with
  Zba, Zbb and Zbs, which v3 has (ChaCha20 a third faster, SHA-256 a quarter).
- **Until its WiFi exists, the P4 builds `station-bare`:** the station's core offline, with the
  station binary's SoC parts taken by path: the boot check of an update, the watchdog, the panic
  handler, the console. The cloud side runs without a network, so the file system and
  `fwupdate FILE` are there.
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

- The P4 maps 4 MB for code and read-only data (esp-hal's `memory.x`), the size of an OTA slot.
- The bring-up image with MbedTLS takes 2.78 MB. RISC-V code is within 3 % of Xtensa's size
  here, so the Core2's station without its WiFi library comes to about 3.3 MB on the P4.
- That leaves room for ESP-Hosted, not much for the fonts of large screens. More needs a
  longer window in esp-hal's `memory.x` and a P4 partition table with larger slots.

## Proof

`tests/soc_p4.py` in m5emu: panic and backtrace, the watchdog's reset and the next boot's
record of it, an update from a file through the other slot and its confirmation, MbedTLS's
self tests, a handshake inside the image and `tlsrec` records both ways. m5emu needs
`tools/ci/m5emu-p4-rng.patch`: its P4 has no random number register.
