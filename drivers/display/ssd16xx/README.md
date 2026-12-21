# ssd16xx

Black/white e-paper panels with a Solomon Systech controller: the SSD16xx family (SSD1681,
SSD1677, the SSD1608 class) and the SSD2683 (UC81xx command set). The controllers' sequences
and waveforms, RGB565 to 1-bit conversion, the partial/full refresh policy, and `Panel`, which
brings the dirty part of a frame to the glass. What differs between SSD16xx parts is data: a
`Spec` (`Spec::ssd1681`, `ssd1677`, `ssd1608` for a glass).

**Not here:** pins, the panel supply, the SPI bus set-up, the crash screen.

**Layer:** drivers (`drivers/display`), over `embedded-hal`; used by the firmware's board runtime.

**Descriptor:** the panel's part names the chip (`ssd1681`, `ssd1677`, `ssd1608`, `ssd2683`), its
`cs`, `dc`, `reset` and `busy` lines (BUSY is high while busy on the SSD16xx, low on the
SSD2683) and its supply. `[station.screen]` gives the rest:

| Field | Config | Meaning |
| --- | --- | --- |
| `pixels = [w, h]` | `Spec::glass` / `ssd2683::Config::glass` | the picture; the glass in RAM order (sources, a multiple of 8, × gates) is it turned by `rotation` and times `scale` |
| `rotation` | `rotation` | the picture on the glass: 0, 90, 180, 270 (the Maza AI's landscape: 270) |
| `scale` | (the board runtime) | glass pixels per picture pixel along each side: 2 on the 3.97" (the UI's type at a readable size) |
| `flip_y` | `Spec::flip_y` | the first gate line at the bottom (`Spec::ssd1677` sets it, as on the 3.97") |

The SSD2683 compares old and new pixels itself only when sent both: its panel keeps a 1-bit copy
of the glass in a buffer the caller lends (15 000 B at 400 × 300).

Golden pictures: `BLESS=1 cargo test` regenerates them. `cargo run --example contact_sheet`
shows the e-paper UI's snapshots after the conversion.
