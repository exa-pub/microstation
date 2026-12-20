# halbus

`embedded-hal` bus adapters: an SPI bus and its chip select as an SPI device, blocking buses
and delays as async ones, and `block_on` for futures that never wait (a panic handler's
crash screen, host tests).

**Not here:** shared buses with locks (the firmware's, on its executor's mutex).

**Layer:** drivers (`drivers/bus`), over `embedded-hal`; used by the firmware and the drivers' tests.
