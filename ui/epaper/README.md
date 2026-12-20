# ui-epaper

The UI profile for a small black/white e-paper screen with two buttons and a slow refresh
(the Waveshare ESP32-S3-ePaper-1.54's 200×200), assembled from `uikit` and speaking
`uimodel`; a pure state machine.

**Not here:** the contract (`uimodel`), shared drawing (`uikit`), I/O and timers (`station`).

**Layer:** UI profiles. Uses `uimodel` and `uikit`; the firmware picks it for a board whose
screen and input are of this class; `station`'s simulator drives it.

Snapshots: `cargo run --example snap` re-renders and accepts them.
