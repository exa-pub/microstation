# Boards as data: `boards/<id>/board.toml`

## Decision

- A board is a descriptor. `firmware/build.rs` reads the selected board's (`tools/boarddesc`)
  and writes Rust: `BoardCaps`, addresses, pins and peripherals as macros (esp-hal's typed
  peripherals), the power-up sequence, and cfg flags that pick one module per function in
  `firmware/src/assemble`. Static dispatch; unused drivers are not linked.
- What data cannot say lives in `boards/<id>/quirks.rs` (the Core2's GPIO0, shared by the
  microphone's clock and the speaker's word select). Most boards should have none.
- The UI profile follows the screen's and the input's class, never the board's id.
- Host tests get every board's `BoardCaps` from `stationsim::boards`, generated the same way.

## Format

Two halves. The **wiring** says what the board is and nothing about MicroStation; it is
the table we propose to m5emu, whose `device.toml` has the same `[chip]`:

| Table | Holds |
| --- | --- |
| `[board]` | vendor, title, the m5emu device id |
| `[chip]` | `soc`, `package`, `module`, `flash_mb`, `psram_mb`, `psram` |
| `[bus.<id>]` | `kind` (i2c, spi, i2s, uart, sdmmc, usb-serial-jtag), `port`, pins, clock |
| `[shared_pins]` | a GPIO used by several bus pins on purpose |
| `[part.<id>]` | `chip` (m5emu's chip id), `bus`, `addr`, `cs`/`dc`, lines: `reset`, `int`, `busy`, `supply`, `enable`; an ADC's `inputs` (`mic`, `ref`, `none`) |
| `[line]` | named lines: `pin` (a SoC GPIO) or `at = "part.pin"` (a PMIC rail or pin, an expander's `p<n>` or `pwm`), `active`, rail `mv` |
| `[power]` | `pmic`, `keep_on`, `latch`, `battery`, `up`: register writes and modifies, lines on/off, delays, in order |
| `[screen]` | `part`, `pixels`, `color`, `refresh`, `backlight`, `corner_radius`; a DCS panel's `offset`, `swap_xy`, `mirror_x`, `mirror_y`, `bgr`, `invert` |
| `[input]` | `touch`, `touch_area` (the chip's range), `touch_mirror_x`/`_y`, `touch_swap_xy`, `touch_size`, `touch_keys`, `keys` (GPIO keys) |
| `[audio]` | `codec`, `mic`, `speaker`, `duplex`, `echo_ref`; a board loopback's `tdm`, `mic_slot`, `ref_slot` |
| `[console]` | the bus of the log and the debug console |

`echo_ref` is one of `codec-internal` (a codec's DAC fed back to its ADC), `board-loopback`
(the speaker's signal wired to a microphone channel), `dsp`, `software-only`, `none`.

How the runtime reads it:

- A line on a part is switched over I2C; the PMIC's and expanders' code is linked only for
  the chips a board's lines sit on. An expander is set up, every output off, before its first
  line in `up`.
- A SoC line takes its first level in `up` at reset, before any bus; its later steps run in
  order. A reset pulse on a SoC pin is two steps and a delay.
- The backlight follows its line: a SoC pin is PWM, a PMIC rail with `mv` is dimmed by its
  voltage, an expander's `pwm` by its duty, anything else is on or off.
- A GT911's INT is driven to its `addr`'s level while `up` runs: the reset there picks the
  address.

**MicroStation's choices** are in `[station]`: the id, the name, the audio rates its drivers
are set up for, the key roles, tuning measured on the board (codec levels, settle times).
The caps derive from both halves: a part of kind `rtc` gives `rtc: true`, three touch keys give
`KeyClass::Abc`.

## Why

- m5emu describes boards for its emulator; its pins and buses are in Rust today. One table
  read by both (`tools/boardgen` later) avoids two hand-kept copies that drift.
- Register-level power-up keeps the bytes on the bus exactly as measured; a semantic rail
  table would lose the order the vendor's sequence depends on.
- Checks at build time: a pin used twice, a flash or input-only pin driven, an unknown name,
  two parts at one address fail the build, not the bench.
