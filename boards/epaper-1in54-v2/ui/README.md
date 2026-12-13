# epaper-1in54-v2-ui

The Waveshare ESP32-S3-ePaper-1.54's screens: 200×200, 1 bit, two buttons, slow refresh,
assembled from `uikit` and speaking `uimodel`; a pure state machine.

**Not here:** the contract (`uimodel`), shared drawing (`uikit`), I/O and timers (`station`).

**Layer:** frontends (a board's UI). Uses `uimodel` and `uikit`; used by `firmware` for this
board and by `station`'s simulator.

Snapshots: `cargo run --example snap` re-renders and accepts them.
