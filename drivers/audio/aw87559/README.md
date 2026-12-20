# aw87559

The Awinic AW87559 mono class-K amplifier (analog input, a boost converter): on and off, the
gain in 1.5 dB steps, the chip ID.

**Not here:** the codec that feeds it, the chip's supply, the AGC and boost tuning (power-on
values).

**Layer:** drivers (`drivers/audio`), over `embedded-hal-async`; used by the firmware's board
runtime.

**Descriptor:**
- `[[wiring.part]]`: `chip = "aw87559"`, `bus`, `address` (0x58–0x5B by the AD pin; 0x5B on the Echo
  Pyramid).
- `[station.audio] speaker = "<id>"` after the codec (`speaker` lists the codec, then the amplifier).
  `[station]`: the gain (the Echo Pyramid: 16.5 dB, as xiaozhi).
