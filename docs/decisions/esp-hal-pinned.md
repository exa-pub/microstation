# esp-hal pinned at 1.2.3, with patches

## Decision

Stay on esp-hal 1.2.3, esp-rtos 0.4.0 and esp-radio 1.0.0-beta.1 from crates.io, with the
`esp` toolchain at rustc 1.97, and vendor what needs a fix ([vendored-crates.md](vendored-crates.md)).

## Why not esp-hal 1.3

1.3 fixes defects we met (flash-write deadlock, cache live lock, cross-core context
corruption, lost SPI DMA completions), but:

- esp-radio for 1.3 is not on crates.io, only a git tag;
- 1.3 needs rustc 1.100, whose Xtensa toolchain builds S3 images that do not start on the
  Waveshare board (even a minimal program); the same built with 1.97 runs;
- its flash driver writes the PSRAM cache back before every flash operation (about 9 ms
  each in the emulator).

## What we do instead

- Backports in the vendored esp-hal and esp-radio.
- `SafeFlash` parks the other core at a task boundary inside one critical section.
- A timer interrupt per core ends a cache live lock: insurance, not a proven cure.
- Deadlines on I2C and microphone waits.

## Revisit when

esp-radio for 1.3 is on crates.io and a newer toolchain runs on the S3. Then: esp-log,
the new `esp_rtos::start`, `esp_hal::flash` instead of `SafeFlash`, and drop the backports.
