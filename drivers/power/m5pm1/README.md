# m5pm1

Drives M5Stack's M5PM1 power-management MCU over I2C: start-up (ID, idle sleep and watchdog
off), its switches (3.3 V DC-DC and LDO, 5 V boost, charger, LED), the five GPIOs as outputs
and inputs, battery and input voltages, the power source, the power key's clicks, power-off.

**Not here:** the address, what the rails and pins feed, the PWM and NeoPixel functions, timed
wake-up, the hold register.

**Layer:** drivers (`drivers/power`), over `embedded-hal`; used by the firmware's board runtime.

**Descriptor:**
- the part `pmic`: `chip = "m5pm1"`, `bus` (100 kHz: the chip's default speed), `address = 0x6E`.
- `[station.power]`: `pmic`, `keep_on` (switches no write may turn off, as `dcdc`), `battery = "pmic"`.
- `[wiring.lines]`: a switch as `"pmic.dcdc"`, `"pmic.ldo"`, `"pmic.boost"`, `"pmic.charge"` or
  `"pmic.led"`; a GPIO as `"pmic.p<n>"` (n = 0..4) with `active`. The board runtime calls
  `begin`, then `init_pins` with every output line at its off level, then `set_pin`. The
  StickS3: p2 the LCD and audio supply, p3 the amplifier, p0 the charger's status (input).

**Unverified:** written from the M5PM1 datasheet and M5Unified; m5emu has only a stub of the
chip and no board has run it. The interrupt flags' "write 0 to clear" is M5Unified's reading
(the datasheet does not say), as is 100 kHz being needed.
