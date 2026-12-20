# dcs-qspi

Drives a MIPI-DCS controller on quad SPI (ST77916, CO5300, SH8601, SPD2010, AXS15231B,
ST77922): set-up, display on/off, AMOLED brightness, RDDID, pixel windows. What differs is
data: a `Controller` (opcodes, window rules), a table in `init`, a `Panel`.

**Not here:** the bus set-up (`esp-hal` SPI, half duplex, quad), pins, reset, supplies,
backlight, framebuffer; plain SPI panels ([dcs-spi](../dcs-spi/README.md)); the touch sides.

**Layer:** drivers (`drivers/display`), over its own `QspiBus`; used by the board runtime.

## What the bus does (`QspiBus`)

Each access: opcode (8 bits), address `cmd << 8` (24 bits), data; MSB first, mode 0.

| Call | CS | Phases |
| --- | --- | --- |
| `write(op, cmd, data)` | one select | all on one line |
| `read(op, cmd, buf)` | one select | header on one line, `buf` in on one line, no dummy |
| `begin_quad(op, cmd)` | stays low | opcode on one line, address on one (32h) or four (12h) |
| `write_quad(data)` | still low | four lines, any length (split for DMA) |
| `end()` | high | after the last transfer, also after an error |

CS is a GPIO: the header is the command and address phase of the first half-duplex write,
later chunks are data only. Xiaozhi reads RDDID at a low clock before the fast one.

## Descriptor (`board.toml`)

The part: `chip`, `table` (an `init` name), `cs`, `clk`, `d0..d3`, optional `reset` (none:
`soft_reset`), for an AMOLED the brightness. `[station.screen]` as for dcs-spi: `pixels`, `offset`
(xiaozhi's `set_gap`), `swap_xy`, `mirror_x/y`, `bgr`, `invert`.

- Waveshare ST77916 boards pick `table` by RDDID: 00 02 7F 7F `ST77916_V2`; 00 7F 7F 7F
  `ST77916` (`ST77916_V1` on the 1.85B).
- Tables carry no MADCTL: give the effective one (AMOLED 2.16: 20h, 1.43C: C0h).
