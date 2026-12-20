# lp5562

Drives the TI LP5562 LED driver over I2C: chip enable with the internal clock, every channel
(R, G, B, W) under direct I2C control, each channel's PWM duty and current, reset.

**Not here:** the address, what the channels light (a backlight, an RGB LED), the program
engines, the logarithmic dimming curve.

**Layer:** drivers (`drivers/led`), over `embedded-hal`; used by the firmware's board runtime.

**Descriptor:**
- `[part.<id>]`: `chip = "lp5562"`, `bus`, `addr` (0x30–0x33; 0x30 on the AtomS3R).
- `[line]`: a channel as `at = "<id>.r"`, `"<id>.g"`, `"<id>.b"` or `"<id>.w"`; its level is
  the PWM duty (0..255). `[screen] backlight` names a channel line (the AtomS3R: `w`).
- `init` after the part's supply is up; it waits 500 µs after the enable, as the datasheet asks.
