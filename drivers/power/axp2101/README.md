# axp2101

Drives an AXP2101 power-management IC over I2C: register access with a guarded read-modify-write,
the DC-DC and LDO rails (switch and voltage), power status, battery voltage and the fuel gauge's
percent, the power key's presses, charger on/off, power-off. Waveshare's TG28 is driven as an
AXP2101 (as xiaozhi does; its own register map is not published, its chip ID unchecked).

**Not here:** the address, the power-up sequence (board data), what the rails feed.

**Layer:** drivers (`drivers/power`), over `embedded-hal`; used by the firmware's board runtime.

**Descriptor:**
- the part `pmic`: `chip = "axp2101"` (or `"tg28"`), `bus`, `address = 0x34`.
- `[station.power]`: `pmic`, `keep_on` (DC-DCs, as `dcdc1`), `battery = "pmic"`, `up`: register
  `write`/`modify` steps. For the battery the steps turn on the ADC (0x30 bit 0), the gauge
  (0x18 bit 3) and battery detection (0x68 bit 0); for the key's presses 0x41 bits 3 and 2.
- `[wiring.lines]`: a rail by its name, `"pmic.aldo3"` (`dcdc1`..`dcdc5`, `aldo1`..`aldo4`,
  `bldo1`, `bldo2`, `cpusldo`, `dldo1`, `dldo2`): on = enabled. `active = "low"` for a rail
  that holds a reset while off; `[station.screen] backlight_mv = [lo, hi]` for a backlight dimmed
  by the rail's voltage.
