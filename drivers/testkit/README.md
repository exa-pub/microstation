# testkit

Test doubles for the driver crates' host tests: an I2C bus with register-file devices, one
with scripted answers, an SPI bus and pins that record into one log, a counting delay,
`block_on`.

**Not here:** behavioural models of one chip (they stay in that driver's `tests/`).

**Layer:** drivers, host only (a dev-dependency).
