# Boards as data: `boards/<id>/board.toml`

## Decision

- A board is a descriptor. `firmware/build.rs` reads the selected board's (`tools/boarddesc`)
  and writes Rust: `BoardCaps`, addresses, pins and peripherals as macros, the power-up
  sequence, and cfg flags that pick one module per function in `firmware/src/assemble`.
  Static dispatch; unused drivers are not linked.
- What data cannot say lives in `boards/<id>/quirks.rs`. Most boards should have none.
- The UI profile follows the screen's and the input's class, never the board's id.

## Two halves

**The wiring** is m5emu's, whose catalog is the source of truth for the boards: `[chip]`
and `[wiring]` have the schema of its `device.toml` (m5emu `docs/wiring.md`), the keys the
firmware reads, same names, same line syntax. `[board]` adds the vendor, the m5emu id and
the look's `touch` range.

- `tools/boarddesc/m5emu.py import` drafts a board from `m5emu --wiring`; `verify` compares
  a board with m5emu's and runs in `tests/boards.py`. A conflict fails; what one side
  lacks is a note.
- Lines are compared by what they come to. A board may name a line m5emu writes in place,
  or split a conjunction (`speaker = all of the supply and the enable`) into the lines the
  firmware switches: the firmware switches named lines only.
- A named line on a SoC pin is an output set up at power-up; one written in place on a part
  is that part's driver's pin. Lines the firmware cannot switch (`pmic.on`, a hook's output)
  are fine until something it uses names them.

**MicroStation's choices** are in `[station]`: the id, the name, the audio rates, the console,
how each bus runs (`[station.bus]`: port, clock), the roles (`screen.part`, `input.touch`,
`audio.codec`/`mic`/`speaker`, `power.pmic`), the power-up sequence, the panel set-up
(mirroring, BGR, inversion, offset), the ES7210's slots and microphone inputs, key roles and
tuning measured on the board. The caps derive from both halves: a part of kind `rtc` gives
`rtc: true`, three touch keys `KeyClass::Abc`.

## Why

- One description, read by the emulator and the firmware, instead of two that drift. The
  build does not need m5emu: the copy is checked, not generated, at build time.
- Roles stay explicit: a board's wiring may hold parts the firmware does not drive yet.
- Register-level power-up keeps the bytes on the bus exactly as measured; a semantic rail
  table would lose the order the vendor's sequence depends on.
- Checks at build time: a pin used twice, a flash or input-only pin driven, an unknown name,
  two parts at one address fail the build, not the bench.
