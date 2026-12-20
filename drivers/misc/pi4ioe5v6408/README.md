# pi4ioe5v6408

Drives the Diodes PI4IOE5V6408 8-bit IO expander: pins as outputs and inputs, the inputs'
pull resistors, the ID register.

**Not here:** the address, what the pins are wired to, the INT line, interrupt masks.

**Layer:** drivers (`drivers/misc`), over `embedded-hal`; used by the firmware's board runtime.

**Descriptor:**
- `[[wiring.part]]`: `chip = "pi4ioe5v6408"`, `bus`, `address` (0x43 or 0x44; 0x43 on M5Stack's Echo
  Base), `int`.
- `[wiring.lines]`: a pin as `"<id>.p<n>"` (n = 0..7) with `active`, `pull = "up"` or `"down"`
  for an input. The board runtime calls `init` with every output line at its off level and the
  pulls, then `set_pin`; `pin` and `pins` read inputs. The Echo Base's amplifier enable is p0.
