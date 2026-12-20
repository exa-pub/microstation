# ui-touch-rect

The UI profile for a rectangular colour screen with touch (the M5Stack Core2's 320×240 and
its three keys below the glass), assembled from `uikit` and speaking `uimodel`; a pure state
machine.

**Not here:** the contract (`uimodel`), shared drawing (`uikit`), I/O and timers (`station`).

**Layer:** UI profiles. Uses `uimodel` and `uikit`; the firmware picks it for a board whose
screen and input are of this class; `station`'s simulator and `convo`'s tests drive it.

Snapshots: `cargo run --example snap` re-renders and accepts them.
