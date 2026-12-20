# ui-round

The UI profile for a round colour screen (240 to 466 px across: the Waveshare round LCDs and
AMOLEDs, VoCat, the M5Dial, SenseCAP Watcher), by touch, a knob or a key, drawn in
touch-rect's visual language and speaking `uimodel`.

- Content stays in the inscribed circle: lists turn like a dial with the focused row in the
  middle, actions sit on the lower arc, calls and dictation draw their sound around a disc,
  progress runs round the rim.
- Touch: a tap picks an item, a vertical swipe turns the list or the chat's pages, a swipe
  to the right goes back. A knob or keys work as on `ui/compact` (`uifocus`).
- From 360 px across the faces are a step larger (the round panels are dense).

**Not here:** navigation (`uifocus`), the contract (`uimodel`), I/O and timers (`station`).

**Layer:** UI profiles. The firmware picks it with `[station] ui = "round"`, and for a round
glass.

Snapshots: `cargo run --example snap` re-renders and accepts them, and writes the contact sheets.
