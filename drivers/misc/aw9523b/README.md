# aw9523b

Drives the Awinic AW9523B: 16 pins (P0.0–P0.7, P1.0–P1.7) as outputs and inputs, port 0
push-pull, a pin as a constant-current LED sink with 256 steps, the chip ID.

**Not here:** the address, what the pins are wired to, the INT line (the board's GPIO; reading
the pins releases it).

**Layer:** drivers (`drivers/misc`), over `embedded-hal`; used by the firmware's board runtime.

**Descriptor:**
- `[[wiring.part]]`: `chip = "aw9523b"`, `bus`, `address` (0x58–0x5B; 0x58 on the CoreS3), `int`.
- `[wiring.lines]`: a pin as `"<id>.p<n>"` (n = 0..15, P1.x is 8 + x) with `active`. The board
  runtime calls `init` with every output line at its off level, then `set_pin`; `pin` and
  `pins` read inputs (the CoreS3's touch interrupt comes in on P1.2).
- An LED pin: `"<id>.p<n>"` with `led = true`; its level is the current step (0..255).
