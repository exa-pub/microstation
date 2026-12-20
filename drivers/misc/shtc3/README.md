# shtc3

The SHTC3 temperature and humidity sensor: probe, one measurement with CRC checks, sleep.

**Not here:** when to measure; the board's self-heating offset is the caller's.

**Layer:** drivers (`drivers/misc`), over `embedded-hal-async`; not used by the firmware yet.
