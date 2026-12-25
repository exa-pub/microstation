# Image size: built for size, hot code by hand

## Decision

- Fat LTO, one codegen unit, `core`/`alloc` built for size, no panic locations,
  `debug!`/`trace!` compiled out, MbedTLS with only the algorithms the hosts need.
- **The firmware crate builds at `opt-level = "z"`.** Every function generic over the
  platform (most of grokclient, convo, grokvoice, appsvc and station) is instantiated there,
  and it is the LTO level. At `"s"` it costs about 120 KB more flash for a few percent fewer
  instructions in a call.
- DSP and crypto crates (`audiokit`, `sonic`, `chachapoly`, `tlsrec`) and esp-hal at 3;
  `netrun`, `nettcp`, `uikit`, `ui-touch-rect` and wasmi at `"s"`.
- Hot code that competes with PSRAM data for the cache goes to IRAM by linker pattern
  (`firmware/iram.x`): the record cipher, the network task, our TCP, the radio's receive path,
  MbedTLS's curve arithmetic.
- Switch tables stay in flash: in RAM they would take 28 KB from the main stack.

## Rules for hot code

1. Look for small calls in the loop first (`copy_from_slice` of a few bytes is a `memcpy`
   at `"z"`, an iterator adapter such as `chunks_exact_mut` a call per element).
2. If a loop needs inlining, put it in a small crate with its own level (as `netrun`), or use
   `#[optimize(speed)]`.
3. Measure instructions in the emulator; board timings vary several percent with code layout.

## Limits

- ESP32 code: at most 3,342,304 B of instruction flash (`irom_seg` up to 0x40400000: all the
  flash MMU maps for instructions, [vendored-crates.md](vendored-crates.md)).
- ESP32-P4: 6 MB of code and read-only data together, its OTA slot (vendored `memory.x`).
- An image must fit its OTA slot (4 MB Core2, 3.6 MB Waveshare, 6 MB P4). `./size.sh` checks it.
