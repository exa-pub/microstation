# core2-v13-ui

The M5Stack Core2's screens: 320×240 colour, touch and three keys, assembled from `uikit`
and speaking `uimodel`; a pure state machine.

**Not here:** the contract (`uimodel`), shared drawing (`uikit`), I/O and timers (`station`).

**Layer:** frontends (a board's UI). Uses `uimodel` and `uikit`; used by `firmware` for this
board, and by `station`'s simulator and `convo`'s tests.

Snapshots: `cargo run --example snap` re-renders and accepts them.
