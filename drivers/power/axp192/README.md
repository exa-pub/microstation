# axp192

Drives an AXP192 power-management IC over I2C: register access with a guarded read-modify-write,
DC-DC voltages, output switches, GPIO levels, PWM1, power status and battery voltage.

**Not here:** the address, the power-up sequence (board data), what the rails and GPIOs feed,
battery percentages.

**Layer:** drivers (`drivers/power`), over `embedded-hal`; used by the firmware's board runtime.
