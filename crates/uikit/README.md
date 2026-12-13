# uikit

The drawing toolkit the boards' screens share: canvas, geometry, colours and themes, fonts,
text layout, icons, QR codes, avatars, strings.

**Not here:** the contract (`uimodel`), screens and layouts of a board (`boards/<id>/ui`).

**Layer:** frontends (the bottom). No dependencies here; used by `uimodel`, `appsvc` (app
text), the boards' UIs, `firmware` (panic screen) and `station`'s simulator.
