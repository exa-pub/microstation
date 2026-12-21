# uifocus

The state machine of the focus-driven UI profiles (`ui/compact`, `ui/round`, `ui/oled`): what the
backend said, where the user is, and what one to three keys, a knob or a tap on an item do.
Every screen is a set of items with one focused; any input becomes an intent (next, previous,
select, back, hold, pick). The profiles map touches to intents, lay the screens out and draw
with the widgets here (`kit`, touch-rect's look). Feature `scenes`: the sample screens of
their snapshot tests.

**Not here:** drawing and layout (the profiles), the contract (`uimodel`), I/O and timers
(`station`).

**Layer:** UI contract and toolkit. Uses `uimodel` and `uikit`.
