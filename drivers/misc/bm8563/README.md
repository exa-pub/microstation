# bm8563

Reads and sets a BM8563 real-time clock over I2C: the BCD date and time, and whether the clock
lost power.

**Not here:** the address, range checks and Unix time conversion, time zones.

**Layer:** drivers (`drivers/misc`), over `embedded-hal`; used by the firmware's board runtime.
