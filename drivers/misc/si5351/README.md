# si5351

Drives the Skyworks (Silicon Labs) Si5351 clock generator as an audio master clock: every
output off, the crystal's load, then MCLK = 256 fs on one output from PLLA, for the 8 kHz and
11.025 kHz families of rates (16 and 24 kHz included).

**Not here:** the address, the crystal's frequency (board data), PLLB, spread spectrum, other
frequency plans.

**Layer:** drivers (`drivers/misc`), over `embedded-hal`; used by the firmware's board runtime.

**Descriptor:**
- `[[wiring.part]]`: `chip = "si5351"`, `bus`, `address = 0x60`, `xtal_hz` (27 MHz on the Echo
  Pyramid, as xiaozhi's board code has it), `load_pf` (6, 8 or 10).
- The I2S bus's `mclk` as `"<id>.clk<n>"` (n = 0..2; the Echo Pyramid's codecs: clk1).
  The board runtime calls `init`, then `set_mclk` at the audio rate before the codecs' `init`.

Why on a board: the AtomS3R's connector to the Echo Pyramid has no MCLK line, so the Pyramid
makes its ES8311's and ES7210's master clock itself.
