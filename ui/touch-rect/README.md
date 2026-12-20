# ui-touch-rect

The UI profile for a rectangular colour touch screen of any size (the M5Stack Core2's 320×240
with its three keys below the glass; the S3 touch boards from 240×240 to 480×320), assembled
from `uikit` and speaking `uimodel`; a pure state machine.

- Layout comes from the `ScreenDesc`: four classes (compact, portrait, landscape, large) decide
  what sits side by side; text sizes stay, as bigger panels have fewer pixels per millimetre.
- Content keeps inside rounded corners. Without the labelled keys, home's dock does their work.

**Not here:** the contract (`uimodel`), shared drawing (`uikit`), I/O and timers (`station`).

**Layer:** UI profiles. Uses `uimodel` and `uikit`; the firmware picks it for a board whose
screen and input are of this class; `station`'s simulator and `convo`'s tests drive it.

Snapshots: `cargo run --example snap` re-renders and accepts them.
