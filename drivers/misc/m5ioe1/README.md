# m5ioe1

Drives M5Stack's M5IOE1, an IO expander that is firmware on a PY32 microcontroller: 14 pins
(IO1–IO14) as push-pull outputs and inputs with pulls, the four PWM channels, the NeoPixel
string it drives, its I2C idle sleep off. It waits 500 µs after every transfer, as the
firmware needs.

**Not here:** the address, what the pins are wired to, the INT line, the ADC, the RTC RAM.

**Layer:** drivers (`drivers/misc`), over `embedded-hal`; used by the firmware's board runtime.

**Descriptor:**
- `[[wiring.part]]`: `chip = "m5ioe1"`, `bus` (100 kHz), `address` (0x4F on the StopWatch and the
  Chain Captain, 0x6F on the StackChan's base), `int`, `leds` (the string's length, up to 32).
- `[wiring.lines]`: a pin as `"<id>.p<n>"` (n = 0..13 is IO(n+1)) with `active`, `pull` for an
  input; a PWM channel as `"<id>.pwm<n>"` (n = 1..4), its level the duty (0..4095).
  An LED of the string as `"<id>.led<n>"` (n = 0..leds−1, `set_leds`). The board
  runtime calls `begin`, then `init` with every output line at its off level, then `set_pin`.
