# Boards as data: `boards/<id>/board.toml`

## Decision

- A board is a descriptor. `firmware/build.rs` reads the selected board's (`tools/boarddesc`)
  and writes Rust: `BoardCaps`, addresses, pins and peripherals as macros, the power-up
  sequence, and cfg flags that pick one module per function in `firmware/src/assemble`.
  Static dispatch; unused drivers are not linked.
- What data cannot say lives in `boards/<id>/quirks.rs`. Most boards should have none.
- The UI profile follows the screen's and the input's class, never the board's id;
  `[station] ui` names it where the class does not say it.

## Two halves

**The wiring** is m5emu's, the boards' source of truth: `[chip]` and `[wiring]` have its
`device.toml` schema (m5emu `docs/wiring.md`), the keys the firmware reads. `[board]` adds
the vendor, the m5emu id, the look's `touch` range, and `verified = "hardware"` on boards
tested on the real board: only those get release files ([ci-boards.md](ci-boards.md)).

- `tools/boarddesc/m5emu.py import` drafts a board from `m5emu --wiring`; `verify` compares
  a board with m5emu's and runs in `tests/boards.py`. A conflict fails; what one side
  lacks is a note.
- Lines are compared by what they come to: a board may name a line m5emu writes in place,
  or split m5emu's `all` into the lines the firmware switches (named lines only).
- A named line on a SoC pin is an output set up at power-up; one written in place on a part
  is that part's driver's pin. Lines the firmware cannot switch (`pmic.on`, a hook's output)
  are fine until something it uses names them.

**MicroStation's choices** are in `[station]`: id, name, audio rates, console, how each bus
runs (`[station.bus]`), the roles (`screen.part`, `input.touch`, `audio.*`, `power.pmic`),
the power-up sequence, the panel set-up, the ES7210's slots and microphone inputs, key roles,
the UI profile where needed, tuning measured on the board. The caps derive from both halves
(a part of kind `rtc` gives `rtc: true`, one key without touch `KeyClass::One`). `echo_ref`:
`codec-internal`, `board-loopback` (the speaker's signal on a microphone input), `dsp`,
`software-only`, `none`.

The runtime:

- Lines on parts go over I2C; only the PMICs, expanders and LED drivers a board uses are
  linked. Such a part is set up, outputs off, before its first line in `up` (an M5PM1 first:
  its set-up wakes it).
- The board's I2C bus is the one named `i2c`, else the one its audio parts are on. A second
  one holds only parts with lines (the AtomS3R's LP5562); the touch chip may have its own.
- A supply the screen or another part shares with the audio stays on: `up` switches it.
- A SoC line starts at its first level in `up`; later steps run in order.
- A DCS panel without `cs` (tied active, or held by a line in `up`) must be alone on its bus.
- Backlight: a SoC pin is PWM, a PMIC rail its voltage (`backlight_mv`), an expander's `pwm`
  or an LED driver's channel its duty, any other line on/off. An AMOLED has none: `[station.screen] backlight = "panel"`
  is its own brightness (WRDISBV), sent between two frames.
- A GT911's INT holds its `address`'s level through `up`, whose reset straps the address.
- A supply a chip's I2C side answers behind (m5emu's `bus_power`) is switched on in `up` and
  never off: the audio engine does not switch it with the codec.
- The S3's console is USB-Serial-JTAG or UART0 (`[station] console`); the board's feature names
  the chip with its log's port (`chip-esp32s3`, `chip-esp32s3-uart`), as esp-println builds one.
- Keys: `[station.input] keys` names the ones the UI reads, as A, B, C (default: every key on
  a SoC pin); a key to ground gets the pull-up. Keys on a resistor ladder (one pad, on ADC1)
  are read every 20 ms: each is held while the pad is within halfway of its neighbours' volts. One `encoder` key is a knob (of two,
  `[station.input] knob` names it): its detents are clicks of A and C, its push (the one key) B. `[station.power] off_key` drops the latch.
  `pmic` as the last key is an M5PM1's power key: a click is that key, two switch the board off.
  Keys of a keypad (a T-Keyboard on I2C: `keypad`, `cell`) are polled in its raw mode, a bit
  per key held; they are read also beside a touch panel.
- A quad SPI panel's bus lists SIO0..3 as `data`; `[station.screen] table` and `rddid` pick
  its set-up. The AXS15231B takes no row address there: every flush sends the rows from 0
  down to the lowest dirty one. A touch chip may have an I2C bus of its own; no other part shares it.
- An OLED (SSD1306, SH1106) sits on the board's `i2c` bus.
- Without a screen, `[station.light]` names the status light: a `strip` of the wiring (`chip`
  `ws2812` or `sk6812`, on the RMT) or a plain LED's `line` (then not the keys' blink LED).
- RGB panels: a bus `kind = "rgb"`, the set-up a `spi` bus ([rgb-panels.md](rgb-panels.md));
  i80 panels: `kind = "i80"`.

## Why

- One description for the emulator and the firmware instead of two that drift; the build
  does not need m5emu (the copy is checked, not generated).
- Roles stay explicit: a board's wiring may hold parts the firmware does not drive yet.
- Register-level power-up keeps the bytes on the bus exactly as measured; a semantic rail
  table would lose the order the vendor's sequence depends on.
- Checks at build time: a pin used twice, a flash or input-only pin driven, an unknown name,
  two parts at one address fail the build, not the bench.
