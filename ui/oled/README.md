# ui-oled

The UI profile for a small 1-bit OLED driven by keys (SSD1306 and SH1106 modules, 128×64 and
128×32: the bread-compact boards, the 0.96" xiaozhi boxes), speaking `uimodel`.

- The state and the keys' meaning are `uifocus`'s; here only layout and drawing.
- Rows of 16 px text, lit on black; the focused row is inverted. 128×64 has a title line
  and three rows, 128×32 two rows and no title.
- QR codes at one pixel a module, beside their text; 128×32 has no room for one.

**Not here:** navigation (`uifocus`), the contract (`uimodel`), the panel (the board runtime).

**Layer:** UI profiles. The firmware picks it for a 1-bit screen with a fast refresh and keys.

Snapshots: `cargo run --example snap` re-renders and accepts them, and writes the contact sheets.
