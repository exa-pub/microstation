# reel: the README's demo

Makes `docs/media/demo.png`, an animated PNG: both boards side by side in drawn enclosures,
going from home to the chats, a chat, a voice message and a call. Every screen is the real
UI. The Core2 runs the firmware image in m5emu, and the e-paper board runs in hostsim.
Both talk to `tools/fakegrok`, which serves the invented bots of
`tools/hostsim/scripts/chat_seed.json`.

```sh
tools/reel/make.sh                 # build, capture (a few minutes), compose
SKIP_CAPTURE=1 tools/reel/make.sh  # compose again after an edit of story.txt
```

It needs what the emulator suites need ([tests](../../tests/README.md)): the `esp` toolchain,
m5emu (`$M5EMU`) and the docker0 address. It uses ports 20700 and up (`$REEL_PORT`).

## How it works

1. `make.sh` builds fakegrok, hostsim and a Core2 cloud image that points at its own fakegrok.
2. `capture.py` drives both boards at once:
   - the Core2 through the emulator harness of `tests/`: it taps, plays the sentences into the
     microphone and saves each new screen from `/api/screenshot.bmp`;
   - the e-paper board through the script `epaper-1in54-v2.txt` with `--frame`.

   It writes the pictures, their times and the marks of the story to `.target/reel/capture/`.
3. The `reel` binary (Rust, `png`) lays the scenes of `story.txt` out on one canvas:
   - the screens are shown 1:1, never scaled;
   - the Core2's body follows m5emu's description of the device;
   - the e-paper case is drawn here, with BOOT above PWR on its side;
   - a new e-paper screen comes with a short flash, and a partial update with a grey frame.

   The APNG is RGBA, each frame only the rectangle that changed. Transparent and anti-aliased
   around the devices, it fits GitHub's light and dark themes; a GIF would have jagged
   corners (1-bit transparency) and banded shadows (256 colours).

## story.txt

```
size 800 470                       canvas
fps 10
scene 2.2 bots bots*1.4            seconds, then Core2 and e-paper: MARK[+SECONDS][*SPEED]
still core2-v13-call.png core2-v13 speaking+2.5
```

A scene plays each board from its mark (`capture.py`'s `rec.mark`, `echo REEL` in the
script), at the given speed. A still cuts one board out of the canvas.

`reel CAPTURE OUT --frames DIR` also writes every frame as a PNG, to look at one by one.
