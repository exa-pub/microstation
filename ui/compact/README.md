# ui-compact

The UI profile for a small colour screen without touch, driven by one to three keys (AtomS3,
StickS3, T-Display, the xiaozhi boards with BOOT and a key or two; 128×128 to 280×240 and bars
like 160×80), drawn in touch-rect's visual language and speaking `uimodel`.

- The state and the keys' meaning are `uifocus`'s; here only layout and drawing.
- Layout comes from the size: a strip (under 100 px tall: side by side), small (short side
  under 170 px: one-line rows, 13–14 px text) or normal.

**Not here:** navigation (`uifocus`), the contract (`uimodel`), I/O and timers (`station`).

**Layer:** UI profiles. The firmware picks it with `[station] ui = "compact"`, and for a
colour screen without touch.

Snapshots: `cargo run --example snap` re-renders and accepts them, and writes the contact sheets.
