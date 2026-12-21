# ui-epaper

The UI profile for a black/white screen with two buttons and a slow refresh, assembled from
`uikit` and speaking `uimodel`; a pure state machine. Measured on the Waveshare
ESP32-S3-ePaper-1.54's 200×200; other glasses (`Glass`, a type: one per build) get the same
grid, the fixed pictures centred, and on a bar (the 2.9" 296×128) side by side.

**Not here:** the contract (`uimodel`), shared drawing (`uikit`), I/O and timers (`station`).

**Layer:** UI profiles. Uses `uimodel` and `uikit`; the firmware picks it for a board whose
screen and input are of this class; `station`'s simulator drives it.

Snapshots: `cargo run --example snap` re-renders and accepts them; `-- glass` draws the other
glasses' contact sheets.
