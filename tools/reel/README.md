# reel: the README's demo

Makes `docs/media/demo.png`, an animated PNG: five boards in drawn enclosures, one per kind of
UI, play the same story at once, from home to the chats, a chat, a voice message and a call.
Every screen is the real UI:

| Device | Board | UI profile | Runs in |
| --- | --- | --- | --- |
| Core2 | `core2-v13` | touch-rect | m5emu, the firmware image |
| e-paper | `epaper-1in54-v2` | epaper | hostsim |
| round | `sp-box-1in28`, 240×240 with touch | round | hostsim |
| stick | `sticks3`, 135×240 with three keys | compact | hostsim |
| OLED | `bread-s3-oled64`, 128×64 with three keys | oled | hostsim |

Each talks to its own `tools/fakegrok`, which serves the invented bots of
`tools/hostsim/scripts/chat_seed.json`.

```sh
tools/reel/make.sh                 # build, capture (a few minutes), compose
SKIP_CAPTURE=1 tools/reel/make.sh  # compose again after an edit of story.txt or the drawing
```

It needs what the emulator suites need ([tests](../../tests/README.md)): the `esp` toolchain,
m5emu (`$M5EMU`) and the docker0 address. It uses ports 20700 and up (`$REEL_PORT`).

## How it works

1. `make.sh` builds fakegrok, hostsim and a Core2 cloud image that points at its own fakegrok.
2. `capture.py` drives all boards at once and writes their pictures, the times and the marks of
   the story to `.target/reel/capture/`:
   - the Core2 through the emulator harness of `tests/`: it taps and plays the sentences into
     the microphone;
   - the others through a hostsim script each, after `setup.txt`. `keys.txt` serves every board
     with three keys.
3. The `reel` binary (Rust, `png`) lays the scenes of `story.txt` out on one canvas:
   - the screens are shown 1:1, never scaled, but the OLED: its 128×64 pixels are drawn two by
     two, with hard edges;
   - the Core2's body follows m5emu's description of the device; the others are generic cases;
   - a new e-paper screen comes with a short flash, and a partial update with a grey frame.

   Keep the canvas under 830 pixels wide: GitHub scales a wider picture down, which blurs the
   text. The APNG is RGBA: transparent and anti-aliased around the devices, it fits GitHub's
   light and dark themes; a GIF would have jagged corners and banded shadows.

A scene plays each board from its mark (`rec.mark` in `capture.py`, `echo REEL` in a script), so
all of them change screens together. `reel CAPTURE OUT.png --frames DIR` also writes every frame as a PNG, to look at one by one.

**To add a board:** its script in `SCRIPTS` of `capture.py`, its enclosure in `src/devices.rs`,
its column in `story.txt`.
