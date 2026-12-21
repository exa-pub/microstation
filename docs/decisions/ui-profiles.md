# UI profiles

## Decision

A profile is the screens of one class of screen and input; the board's class picks it
(`boarddesc`), `[station] ui` where the class is not enough.

| Profile | Screen and input |
| --- | --- |
| `touch-rect` | colour, touch, any rectangle |
| `epaper` | 1-bit, slow, two keys (e-papers, the reflective LCD) |
| `compact` | small colour, 1–3 keys, no touch (128×128 to 280×240, bars like 160×80) |
| `round` | round colour (240–466 across), touch, a knob or keys |
| `oled` | 1-bit and fast, keys (128×64, 128×32) |
| `headless` | no screen: a status light and a key |

`compact`, `round` and `oled` share `uifocus`: the screens as sets of items with one focused, the
navigation, the keys' gestures and the widgets. Every input becomes an intent (next,
previous, select, back, hold, pick); the profiles only lay out, draw and map touches.

The keys, from the e-paper's model (one press moves, twice selects, held goes Home or talks):

| Keys | Next | Select | Back | Home / push-to-talk |
| --- | --- | --- | --- | --- |
| one | press | twice | (Home) | held |
| two | key 1 | key 2 | key 1 twice | key 1 held |
| three | key 1 | key 2 | key 3 | key 1 held |
| knob | turn (both ways) | push | push twice | push held |

A key's double press is waited for only on screens that have a Back. With one key the screens'
own options lead back.

Round: content stays in the inscribed circle. Lists turn like a dial with the focused row in
the middle; actions are round buttons on the lower arc; calls and dictation draw their levels
as bars around a disc; progress runs round the rim. Touch: a tap picks, a vertical swipe turns
a list or the chat's pages, a swipe to the right goes back. From 360 px across the faces are a
step larger: round panels are dense (466 px on 1.43").

OLED: rows of text lit on black, the focused row inverted; QR codes at a pixel a module
beside their text. 128×32 has no room for a QR code.

E-paper elsewhere: the 1.54"'s grid, more rows a page, its pictures centred; a bar (under
160 px tall) sets them side by side. The 3.97" draws at 400×240, doubled (1:1 type: 1.5 mm).

Headless: the status light is the board's screen, one pixel per LED (a plain LED one 1-bit
pixel). Colour says the state (amber setup, blue listening, green speaking, red error), motion
or rhythm says it is busy. The talk key: held talks, a press calls the main bot, hangs up,
interrupts or stops. Questions that need a screen get their safe answer (deny, later, skip).
Setup without a screen (the Wi‑Fi page's link, the sign-in link) is not there yet.

## Why

- The same product on every board: one state machine means one behaviour, tested once; a
  profile cannot drift in what a screen offers.
- Cutting touch-rect's layout to the circle wastes the corners and puts content where the
  glass curves away; a dial and an arc are what a round screen does well.
- Buttons in place of the e-paper's up/down where there are enough keys: select is one press,
  without the double-press wait.
- A light as a screen keeps the UI task, its timing and the contract as they are; the frontend
  stays a pure state machine, tested on the host like the others.
- The e-paper keeps its own navigation for now: its pages, slow refresh and two-key model are
  measured on the board.
